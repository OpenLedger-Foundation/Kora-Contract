import React, {
  createContext,
  ReactNode,
  useContext,
  useEffect,
  useMemo,
  useState,
} from 'react';
import { createWalletManager, WalletManager } from '../wallet/manager';
import type {
  WalletId,
  WalletNetwork,
  WalletOption,
  WalletState,
} from '../wallet/types';

interface WalletContextValue extends WalletState {
  wallets: WalletOption[];
  /**
   * Resolves only when the adapter actually established a session
   * ('connected', or 'network-mismatch' where the session exists but the
   * wallet is on the wrong network). Rejects with the manager-reported
   * failure reason for install-required, adapter, and validation failures
   * so callers can distinguish success from failure (#1367).
   */
  connect: (walletId: WalletId) => Promise<void>;
  disconnect: () => Promise<void>;
}

const WalletContext = createContext<WalletContextValue | undefined>(undefined);

interface WalletProviderProps {
  children: ReactNode;
  expectedNetwork?: Exclude<WalletNetwork, 'unknown'>;
  manager?: WalletManager;
}

export const WalletProvider: React.FC<WalletProviderProps> = ({
  children,
  expectedNetwork = 'testnet',
  manager,
}) => {
  const walletManager = useMemo(
    () => manager ?? createWalletManager(expectedNetwork),
    [manager],
  );
  const [state, setState] = useState<WalletState>(walletManager.getState());

  useEffect(() => {
    walletManager.setExpectedNetwork(expectedNetwork);
  }, [walletManager, expectedNetwork]);

  useEffect(() => {
    const unsubscribe = walletManager.subscribe(setState);
    void walletManager.reconnectLastUsed();

    return () => {
      unsubscribe();
      if (!manager) walletManager.dispose();
    };
  }, [walletManager, manager]);

  const value: WalletContextValue = {
    ...state,
    wallets: walletManager.getWalletOptions(),
    connect: async (walletId) => {
      // The manager reports adapter failures through state, never by
      // rejecting. Inspect the returned state so a failed connection rejects
      // here instead of resolving like a success (#1367).
      const result = await walletManager.connect(walletId);
      if (result.status !== 'connected' && result.status !== 'network-mismatch') {
        throw new Error(result.error ?? `Wallet connection failed (${result.status}).`);
      }
    },
    disconnect: () => walletManager.disconnect(),
  };

  return (
    <WalletContext.Provider value={value}>
      {children}
    </WalletContext.Provider>
  );
};

export const useWallet = (): WalletContextValue => {
  const context = useContext(WalletContext);
  if (!context) {
    throw new Error('useWallet must be used within a WalletProvider');
  }
  return context;
};