/**
 * Treasury API Client
 * 
 * Fetches treasury data from the analytics service backend.
 * All data is read-only and publicly accessible.
 */

import axios, { AxiosError, AxiosInstance, InternalAxiosRequestConfig } from 'axios';

const API_BASE_URL = import.meta.env.VITE_API_BASE_URL || 'http://localhost:3000/api';

export interface TokenBalance {
  asset: string;
  assetCode: string;
  balance: string;
  balanceFormatted: string;
  usdValue?: string;
  contractAddress: string;
  lastUpdated: number;
}

export interface FeeSweep {
  id: string;
  timestamp: number;
  source: string;
  asset: string;
  amount: string;
  amountFormatted: string;
  txHash: string;
  blockExplorerUrl: string;
}

export interface GrantDisbursement {
  id: string;
  timestamp: number;
  recipient: string;
  recipientLabel?: string;
  purpose: string;
  asset: string;
  amount: string;
  amountFormatted: string;
  proposalId?: number;
  proposalUrl?: string;
  txHash: string;
  blockExplorerUrl: string;
  status: 'executed' | 'pending' | 'failed';
}

export interface GovernanceOutcome {
  proposalId: number;
  title: string;
  proposalType: string;
  votingMode: string;
  votesFor: string;
  votesAgainst: string;
  votesAbstain: string;
  quorumRequired: string;
  outcome: 'passed' | 'failed' | 'pending';
  executed: boolean;
  createdAt: number;
  expiresAt: number;
  executedAt?: number;
  forumUrl?: string;
  txHash?: string;
  blockExplorerUrl?: string;
}

export interface TreasuryStats {
  totalValueUsd?: string;
  totalFeesCollected: string;
  totalGrantsDisbursed: string;
  activeProposals: number;
  executedProposals: number;
}

const MAX_RETRIES = 3;
const RETRY_BASE_DELAY_MS = 500;

type RetryableRequestConfig = InternalAxiosRequestConfig & {
  _retryCount?: number;
};

function isRetryableError(error: AxiosError): boolean {
  // Network errors (no response) are transient and should be retried.
  if (!error.response) {
    return true;
  }
  // Only 5xx responses are considered transient; 4xx responses are rejected immediately.
  return error.response.status >= 500;
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

class TreasuryApiClient {
  private api: AxiosInstance;

  constructor(baseUrl: string = API_BASE_URL) {
    this.api = axios.create({
      baseURL: baseUrl,
      timeout: 30000,
      headers: {
        'Content-Type': 'application/json',
      },
    });

    this.api.interceptors.response.use(
      (response) => response,
      async (error: AxiosError) => {
        const config = error.config as RetryableRequestConfig | undefined;

        if (!config || !isRetryableError(error)) {
          return Promise.reject(error);
        }

        const retryCount = config._retryCount ?? 0;
        if (retryCount >= MAX_RETRIES) {
          return Promise.reject(error);
        }

        config._retryCount = retryCount + 1;
        await delay(RETRY_BASE_DELAY_MS * 2 ** retryCount);

        return this.api.request(config);
      }
    );

      (error: AxiosError) => {
        const status = error.response?.status;
        const data = error.response?.data;
        let message: string | undefined;

        if (typeof data === 'string') {
          message = data.trim() || undefined;
        } else if (data && typeof data === 'object') {
          const record = data as Record<string, unknown>;
          const candidate = record.message ?? record.error;
          if (typeof candidate === 'string') {
            message = candidate;
          }

        if (status !== undefined) {
          const detail = message || error.message || 'Request failed';
          return Promise.reject(new Error(`Request failed (${status}): ${detail}`));

        return Promise.reject(error);
  }

  /**
   * Get current treasury balances across all assets
   */
  async getBalances(): Promise<TokenBalance[]> {
    const response = await this.api.get<TokenBalance[]>('/treasury/balances');
    return response.data;
  }

  /**
   * Get fee sweep history with pagination
   */
  async getFeeSweeps(params?: {
    limit?: number;
    offset?: number;
    asset?: string;
    fromDate?: number;
    toDate?: number;
  }): Promise<{ sweeps: FeeSweep[]; total: number }> {
    const response = await this.api.get('/treasury/fee-sweeps', { params });
    return response.data;
  }

  /**
   * Get grant disbursement history
   */
  async getGrants(params?: {
    limit?: number;
    offset?: number;
    status?: string;
    fromDate?: number;
    toDate?: number;
  }): Promise<{ grants: GrantDisbursement[]; total: number }> {
    const response = await this.api.get('/treasury/grants', { params });
    return response.data;
  }

  /**
   * Get governance proposal outcomes affecting treasury
   */
  async getGovernanceOutcomes(params?: {
    limit?: number;
    offset?: number;
    outcome?: string;
  }): Promise<{ proposals: GovernanceOutcome[]; total: number }> {
    const response = await this.api.get('/treasury/governance', { params });
    return response.data;
  }

  /**
   * Get treasury statistics summary
   */
  async getStats(): Promise<TreasuryStats> {
    const response = await this.api.get<TreasuryStats>('/treasury/stats');
    return response.data;
  }

  /**
   * Get fee sweep by transaction hash
   */
  async getFeeSweepByTxHash(txHash: string): Promise<FeeSweep> {
    const response = await this.api.get<FeeSweep>(`/treasury/fee-sweeps/${txHash}`);
    return response.data;
  }

  /**
   * Get grant disbursement by ID
   */
  async getGrantById(id: string): Promise<GrantDisbursement> {
    const response = await this.api.get<GrantDisbursement>(`/treasury/grants/${id}`);
    return response.data;
  }

  /**
   * Get governance proposal by ID
   */
  async getProposalById(id: number): Promise<GovernanceOutcome> {
    const response = await this.api.get<GovernanceOutcome>(`/treasury/governance/${id}`);
    return response.data;
  }
}

// Export singleton instance
export const treasuryApi = new TreasuryApiClient();

// Export class for testing
export { TreasuryApiClient };
