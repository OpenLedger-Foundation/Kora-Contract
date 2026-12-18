import { isNetworkMismatch, normalizeWalletNetwork } from './network';
import { FreighterWalletAdapter, RabetWalletAdapter } from './adapters';
import type {
  StorageLike,
  WalletAdapter,
  WalletSession,
  WalletId,
  WalletNetwork,
  WalletOption,
  WalletState,
} from './types';

export const LAST_WALLET_STORAGE_KEY = 'kora:last-wallet';

const DEFAULT_STATE: WalletState = {
  status: 'disconnected',
  walletId: null,
  address: null,
  walletNetwork: 'unknown',
  expectedNetwork: 'testnet',
};

function browserStorage(): StorageLike | undefined {
  if (typeof window === 'undefined') return undefined;
  try {
    return window.localStorage;
  } catch {
    return undefined;
  }
}

function readLastWallet(storage?: StorageLike): WalletId | null {
  try {
    const value = storage?.getItem(LAST_WALLET_STORAGE_KEY);
    return value === 'freighter' || value === 'rabet' ? value : null;
  } catch {
    return null;
  }
}

function persistLastWallet(
  storage: StorageLike | undefined,
  walletId: WalletId | null,
): void {
  try {
    if (!storage) return;
    if (walletId) storage.setItem(LAST_WALLET_STORAGE_KEY, walletId);
    else storage.removeItem(LAST_WALLET_STORAGE_KEY);
  } catch {
    // Wallet state must remain usable when localStorage is blocked.
  }
}

/**
 * Preserve the adapter's original error code/message instead of collapsing
 * every failure into a generic string. The code is attached to the thrown
 * error so the UI can map known codes to actionable messages.
 */
function toWalletError(error: unknown, fallback: string): Error {
  if (error instanceof Error) {
    const code = (error as Error & { code?: string }).code;
    if (code && !(error as Error & { code?: string }).code) {
      (error as Error & { code?: string }).code = code;
    }
    return error;
  }
  if (typeof error === 'object' && error !== null) {
    const record = error as { code?: string; message?: string };
    const wrapped = new Error(record.message ?? fallback) as Error & {
      code?: string;
    };
    if (record.code) wrapped.code = record.code;
    return wrapped;
  }
  if (typeof error === 'string' && error.length > 0) {
    return new Error(error);
  }
  return new Error(fallback);
}

export class WalletManager {
  private readonly adapters = new Map<WalletId, WalletAdapter>();
  private readonly listeners = new Set<(state: WalletState) => void>();
  private state: WalletState;
  private unsubscribeAdapter?: () => void;
  private operation = 0;

  constructor(
    adapters: WalletAdapter[] = [
      new FreighterWalletAdapter(),
      new RabetWalletAdapter(),
    ],
    expectedNetwork: Exclude<WalletNetwork, 'unknown'> = 'testnet',
    private readonly storage: StorageLike | undefined = browserStorage(),
  ) {
    for (const adapter of adapters) this.adapters.set(adapter.id, adapter);
    this.state = {
      ...DEFAULT_STATE,
      expectedNetwork,
      walletId: readLastWallet(storage),
    };
  }

  getState(): WalletState {
    return { ...this.state };
  }

  getWalletOptions(): WalletOption[] {
    return [...this.adapters.values()].map(({ id, label, installUrl }) => ({
      id,
      label,
      installUrl,
    }));
  }

  subscribe(listener: (state: WalletState) => void): () => void {
    this.listeners.add(listener);
    listener(this.getState());
    return () => {
      this.listeners.delete(listener);
    };
  }

  setExpectedNetwork(
    expectedNetwork: Exclude<WalletNetwork, 'unknown'>,
  ): void {
    if (this.state.expectedNetwork === expectedNetwork) return;

    this.state = { ...this.state, expectedNetwork };
    if (this.state.address && this.state.walletNetwork !== 'unknown') {
      this.state.status = isNetworkMismatch(
        this.state.walletNetwork,
        expectedNetwork,
      )
        ? 'network-mismatch'
        : 'connected';
    }
    this.emit();
  }

  async connect(walletId: WalletId): Promise<WalletState> {
    const token = ++this.operation;
    this.stopAdapterSubscription();

    const adapter = this.adapters.get(walletId);
    if (!adapter) {
      this.setState({
        status: 'error',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: 'Unsupported wallet: ' + walletId,
      });
      return this.getState();
    }

    this.setState({
      status: 'connecting',
      walletId,
      address: null,
      walletNetwork: 'unknown',
      error: undefined,
      installUrl: undefined,
    });

    let installed: boolean;
    try {
      installed = await adapter.isInstalled();
    } catch (error) {
      if (token !== this.operation) return this.getState();
      this.setState({
        status: 'error',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: toWalletError(error, 'Wallet availability check failed.').message,
      });
      return this.getState();
    }

    // Cancellation must be checked before starting another provider request,
    // not merely when its result returns (connect can open an approval prompt).
    if (token !== this.operation) return this.getState();
    if (!installed) {

      this.setState({
        status: 'install-required',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: adapter.label + ' is not installed.',
        installUrl: adapter.installUrl,
      });
      return this.getState();
    }

    try {
      const connection = await adapter.connect();
      if (token !== this.operation) return this.getState();

      this.applyConnection(walletId, connection);
      if (token !== this.operation) return this.getState();
      if (
        this.state.status === 'connected' ||
        this.state.status === 'network-mismatch'
      ) {
        if (this.startAdapterSubscription(adapter, token) &&
            token === this.operation &&
            (this.state.status === 'connected' || this.state.status === 'network-mismatch')) {
          persistLastWallet(this.storage, walletId);
        }
      }
    } catch (error) {
      if (token !== this.operation) return this.getState();

      const walletError = toWalletError(error, 'Wallet connection failed.');
      this.setState({
        status: 'error',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: walletError.message,
      });
    }

    return this.getState();
  }

  async reconnectLastUsed(): Promise<WalletState> {
    const walletId = readLastWallet(this.storage);
    if (!walletId) return this.getState();

    const adapter = this.adapters.get(walletId);
    if (!adapter) return this.getState();

    const token = ++this.operation;
    this.stopAdapterSubscription();

    let installed: boolean;
    try {
      installed = await adapter.isInstalled();
    } catch (error) {
      if (token !== this.operation) return this.getState();
      this.setState({
        status: 'error',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: toWalletError(error, 'Wallet availability check failed.').message,
      });
      return this.getState();
    }

    // Cancellation must be checked before starting another provider request,
    // not merely when its result returns (connect can open an approval prompt).
    if (token !== this.operation) return this.getState();
    if (!installed) {

      this.setState({
        status: 'install-required',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: adapter.label + ' is not installed.',
        installUrl: adapter.installUrl,
      });
      return this.getState();
    }

    let restored: WalletSession | null;
    try {
      restored = await adapter.restore();
    } catch (error) {
      if (token !== this.operation) return this.getState();
      this.setState({
        status: 'error',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: toWalletError(error, 'Wallet session restore failed.').message,
      });
      return this.getState();
    }
    if (token !== this.operation) return this.getState();

    if (!restored) {
      this.setState({
        status: 'disconnected',
        walletId,
        address: null,
        walletNetwork: 'unknown',
        error: undefined,
        installUrl: undefined,
      });
      return this.getState();
    }

    this.applyConnection(walletId, restored);
    if (token !== this.operation) return this.getState();
    if (
      this.state.status === 'connected' ||
      this.state.status === 'network-mismatch'
    ) {
      this.startAdapterSubscription(adapter, token);
    }
    return this.getState();
  }

  async disconnect(): Promise<void> {
    const token = ++this.operation;
    const adapter =
      this.state.walletId === null
        ? und

/* … truncated 3957 chars — edit only what you need near the top … */
