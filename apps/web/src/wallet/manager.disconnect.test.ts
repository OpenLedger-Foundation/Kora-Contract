import { WalletManager } from './manager';
import type { WalletAdapter, WalletId } from './types';

function createMockAdapter(overrides: Partial<WalletAdapter> = {}): WalletAdapter {
  return {
    id: 'mock' as WalletId,
    name: 'Mock Wallet',
    connect: jest.fn().mockResolvedValue({ address: 'GABC123', walletId: 'mock' }),
    disconnect: jest.fn().mockResolvedValue(undefined),
    isConnected: jest.fn().mockResolvedValue(true),
    ...overrides,
  } as unknown as WalletAdapter;
}

describe('WalletManager disconnect', () => {
  it('propagates adapter disconnect errors and keeps the wallet connected', async () => {
    const disconnectError = new Error('adapter disconnect failed');
    const adapter = createMockAdapter({
      disconnect: jest.fn().mockRejectedValue(disconnectError),
    });

    const manager = new WalletManager([adapter]);

    await manager.connect('mock' as WalletId);

    const connectedState = manager.getState();
    expect(connectedState.connected).toBe(true);
    expect(connectedState.walletId).toBe('mock');
    expect(connectedState.address).toBe('GABC123');

    await expect(manager.disconnect()).rejects.toThrow('adapter disconnect failed');

    const stateAfterFailure = manager.getState();
    expect(stateAfterFailure.connected).toBe(true);
    expect(stateAfterFailure.walletId).toBe('mock');
    expect(stateAfterFailure.address).toBe('GABC123');
  });

  it('clears connection state only after a successful adapter disconnect', async () => {
    const adapter = createMockAdapter();

    const manager = new WalletManager([adapter]);

    await manager.connect('mock' as WalletId);
    expect(manager.getState().connected).toBe(true);

    await manager.disconnect();

    expect(adapter.disconnect).toHaveBeenCalledTimes(1);

    const stateAfterSuccess = manager.getState();
    expect(stateAfterSuccess.connected).toBe(false);
    expect(stateAfterSuccess.walletId).toBeUndefined();
    expect(stateAfterSuccess.address).toBeUndefined();
  });
});