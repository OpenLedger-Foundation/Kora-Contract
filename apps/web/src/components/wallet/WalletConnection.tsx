import { useCallback, useEffect, useMemo, useState } from 'react';
import { WalletManager } from '../../wallet/manager';
import type { WalletAdapter, WalletId, WalletState } from '../../wallet/types';

export interface WalletConnectionProps {
  adapters: WalletAdapter[];
  expectedNetwork: 'testnet' | 'mainnet';
  storage?: StorageLike;
}

interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

const ERROR_MESSAGES: Record<string, string> = {
  WALLET_LOCKED: 'Your wallet is locked. Unlock it and try again.',
  WALLET_REJECTED: 'You rejected the connection request in your wallet.',
  USER_REJECTED: 'You rejected the connection request in your wallet.',
  UNSUPPORTED_NETWORK: 'Your wallet is on an unsupported network. Switch networks and try again.',
  NETWORK_MISMATCH: 'Your wallet is on the wrong network. Switch networks and try again.',
};

function getErrorMessage(error?: string): string | null {
  if (!error) {
    return null;
  }
  return ERROR_MESSAGES[error] ?? error;
}

export function WalletConnection({
  adapters,
  expectedNetwork,
  storage,
}: WalletConnectionProps) {
  const [state, setState] = useState<WalletState>({
    status: 'disconnected',
    walletId: null,
    address: null,
    walletNetwork: 'unknown',
    expectedNetwork,
  });

  const manager = useMemo(
    () =>
      new WalletManager({
        adapters,
        expectedNetwork,
        storage,
        onChange: setState,
      }),
    [adapters, expectedNetwork, storage],
  );

  useEffect(() => {
    void manager.restore();
  }, [manager]);

  const handleConnect = useCallback(
    (walletId: WalletId) => {
      void manager.connect(walletId);
    },
    [manager],
  );

  const handleDisconnect = useCallback(() => {
    void manager.disconnect();
  }, [manager]);

  const errorMessage = getErrorMessage(state.error);

  return (
    <div className="wallet-connection">
      {state.status === 'connected' && state.address ? (
        <div className="wallet-connection__connected">
          <span className="wallet-connection__address">{state.address}</span>
          <button type="button" onClick={handleDisconnect}>
            Disconnect
          </button>
        </div>
      ) : (
        <div className="wallet-connection__options">
          {adapters.map((adapter) => (
            <button
              key={adapter.id}
              type="button"
              disabled={state.status === 'connecting'}
              onClick={() => handleConnect(adapter.id)}
            >
              {adapter.label}
            </button>
          ))}
        </div>
      )}

      {state.status === 'install-required' && state.installUrl ? (
        <p className="wallet-connection__install">
          Wallet not installed.{' '}
          <a href={state.installUrl} target="_blank" rel="noreferrer">
            Install it here
          </a>
        </p>
      ) : null}

<div className="flex flex-wrap gap-2">
        {wallets.map((wallet) => (
          <button
            key={wallet.id}
            type="button"
            disabled={status === 'connecting'}
            aria-busy={
              status === 'connecting' && wallet.id === walletId
            }
            onClick={() => void connect(wallet.id).catch(() => undefined)}
          >
            {status === 'connecting' && wallet.id === walletId
              ? 'Connecting ' + wallet.label + '…'
              : 'Connect ' + wallet.label}
          </button>
        ))}
      </div>
      {errorMessage ? (
        <p className="wallet-connection__error" role="alert">
          {errorMessage}
        </p>
      ) : null}
    </div>
    </section>
  );
}
