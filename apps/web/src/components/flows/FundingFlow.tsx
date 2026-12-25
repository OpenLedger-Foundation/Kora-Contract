import React, { useState } from 'react';
import { useI18n } from '../../context/LocaleContext';
import { useTransactionSimulation } from '../../context/SimulationContext';
import { FormattedAmount } from '../localization/FormattedAmount';
import { KillSwitchGate } from '../common/KillSwitchGate';

interface FundingFlowProps {
  listingId?: number;
  defaultAmountUsd?: number;
}

/** Error message codes the wallet adapter sets when the user declines. */
const WALLET_REJECTION_CODES = ['User rejected', 'user rejected', 'User declined', 'Request rejected'];

function isWalletRejection(err: unknown): boolean {
  if (!err) return false;
  const msg = err instanceof Error ? err.message : String(err);
  return WALLET_REJECTION_CODES.some((code) => msg.includes(code));
}

export const FundingFlow: React.FC<FundingFlowProps> = ({
  listingId = 101,
  defaultAmountUsd = 1000,
}) => {
  const { t } = useI18n();
  const { runSimulation } = useTransactionSimulation();

  const [id, setId] = useState<number>(listingId);
  const [contributionAmountUsd, setContributionAmountUsd] = useState<number>(defaultAmountUsd);
  const [txError, setTxError] = useState<string | null>(null);

  const handleFundSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setTxError(null);
    try {
      await runSimulation({
        flowType: 'FUNDING',
        contractAddress: 'C_MARKETPLACE_001',
        methodName: 'fund_invoice',
        args: {
          listingId: id,
          amount: contributionAmountUsd,
          currency: 'USDC',
        },
      });
    } catch (err) {
      if (isWalletRejection(err)) {
        setTxError(t('error.wallet_rejected_signature'));
      } else {
        const detail = err instanceof Error ? err.message : String(err);
        setTxError(`${t('error.transaction_failed')}: ${detail}`);
      }
    }
  };

  return (
    <KillSwitchGate flagName="secondary-market">
      <div className="flow-card max-w-xl mx-auto bg-white border border-gray-200 rounded-2xl p-4 sm:p-6 shadow-sm">
        <h2 className="text-lg font-bold text-gray-900 mb-1">{t('flow.fund_invoice')}</h2>
        <p className="text-xs text-gray-500 mb-6">
          Provide liquidity to SME invoice #{id}. Soroban pre-flight simulation will preview your state change before signing.
        </p>

        <form onSubmit={handleFundSubmit} className="space-y-4">
          <div>
            <label className="block text-xs font-semibold text-gray-700 mb-1">Listing ID</label>
            <input
              type="number"
              value={id}
              onChange={(e) => setId(Number(e.target.value))}
              className="w-full px-3 py-2 border border-gray-300 rounded-xl text-sm focus:ring-2 focus:ring-indigo-500 focus:outline-none"
              required
            />
          </div>

          <div>
            <label className="block text-xs font-semibold text-gray-700 mb-1">Contribution Amount (USDC)</label>
            <input
              type="number"
              value={contributionAmountUsd}
              onChange={(e) => setContributionAmountUsd(Number(e.target.value))}
              className="w-full px-3 py-2 border border-gray-300 rounded-xl text-sm focus:ring-2 focus:ring-indigo-500 focus:outline-none"
              required
              min={10}
            />
            <div className="mt-1 text-xs">
              Local Value: <FormattedAmount amountUsd={contributionAmountUsd} showCanonicalFirst={false} />
            </div>
          </div>

          <button
            type="submit"
            className="w-full mt-4 py-3 bg-indigo-600 text-white font-semibold text-sm rounded-xl hover:bg-indigo-700 transition-colors shadow-sm"
          >
            Simulate & Preview Funding
          </button>

          {txError && (
            <p role="alert" className="mt-3 text-sm text-red-600">
              {txError}
            </p>
          )}
        </form>
      </div>
    </KillSwitchGate>
  );
};
