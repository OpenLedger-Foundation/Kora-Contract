import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import FeeSweepHistory from './FeeSweepHistory';
import * as treasuryApi from '../services/treasuryApi';

vi.mock('../services/treasuryApi', () => ({
  getFeeSweeps: vi.fn(),
}));

const mockedGetFeeSweeps = vi.mocked(treasuryApi.getFeeSweeps);

describe('FeeSweepHistory', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('renders an error state with a retry action when the fetch rejects', async () => {
    mockedGetFeeSweeps.mockRejectedValueOnce(new Error('Network error'));

    render(<FeeSweepHistory />);

    const errorMessage = await screen.findByRole('alert');
    expect(errorMessage).toBeInTheDocument();
    expect(errorMessage).toHaveTextContent(/failed to load fee sweep history/i);

    const retryButton = screen.getByRole('button', { name: /retry/i });
    expect(retryButton).toBeInTheDocument();

    // The empty state must not be shown when the request fails.
    expect(screen.queryByText(/no fee sweeps/i)).not.toBeInTheDocument();
  });

  it('retries the fetch when the retry action is clicked', async () => {
    mockedGetFeeSweeps
      .mockRejectedValueOnce(new Error('Network error'))
      .mockResolvedValueOnce([]);

    const user = userEvent.setup();
    render(<FeeSweepHistory />);

    const retryButton = await screen.findByRole('button', { name: /retry/i });
    await user.click(retryButton);

    await waitFor(() => {
      expect(mockedGetFeeSweeps).toHaveBeenCalledTimes(2);
    });

    expect(await screen.findByText(/no fee sweeps/i)).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('renders the empty state when the fetch succeeds with no entries', async () => {
    mockedGetFeeSweeps.mockResolvedValueOnce([]);

    render(<FeeSweepHistory />);

    expect(await screen.findByText(/no fee sweeps/i)).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /retry/i })).not.toBeInTheDocument();
  });
});