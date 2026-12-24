import React from 'react';
import { useCurrency } from '../../context/CurrencyContext';
import { SupportedCurrency } from '../../types/currency';

const CURRENCIES: Array<{ code: SupportedCurrency; label: string; symbol: string }> = [
  { code: 'USD', label: 'USD (USDC)', symbol: '$' },
  { code: 'NGN', label: 'NGN (Naira)', symbol: '₦' },
  { code: 'KES', label: 'KES (Shilling)', symbol: 'KSh' },
  { code: 'ZAR', label: 'ZAR (Rand)', symbol: 'R' },
  { code: 'GHS', label: 'GHS (Cedi)', symbol: 'GH₵' },
];

export const CurrencySwitcher: React.FC = () => {
  const { currency, setCurrency } = useCurrency();

  return (
    <div className="currency-switcher relative inline-block text-left">
      <div
        role="group"
        aria-label="Select Preferred Currency"
        className="inline-flex items-center gap-1 rounded-lg border border-gray-300 bg-white p-1"
      >
        {CURRENCIES.map((c) => (
          <button
            key={c.code}
            type="button"
            onClick={() => setCurrency(c.code)}
            aria-pressed={c.code === currency ? 'true' : 'false'}
            className="px-2.5 py-1.5 rounded-lg border border-gray-300 bg-white text-sm font-medium text-gray-700 hover:bg-gray-50 focus:outline-none focus:ring-2 focus:ring-indigo-500"
          >
            {c.symbol} {c.code}
          </button>
        ))}
      </div>
    </div>
  );
};