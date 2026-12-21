import React, { createContext, useContext, useState, ReactNode } from 'react';
import { FxRateData, SupportedCurrency } from '../types/currency';
import { fxService } from '../services/fxService';

interface CurrencyContextType {
  currency: SupportedCurrency;
  setCurrency: (currency: SupportedCurrency) => void;
  convertAmount: (amountUsd: number) => {
    convertedAmount: number;
    formattedCanonical: string;
    formattedConverted: string;
    rateData: FxRateData;
  };
}

const CurrencyContext = createContext<CurrencyContextType | undefined>(undefined);

// Intl.NumberFormat construction is measurably slow; Number.prototype.toLocaleString(locale, options)
// is spec'd (ECMA-402) to behave identically to `new Intl.NumberFormat(locale, options).format(x)`,
// so caching the formatter instance per locale+options pair below preserves byte-for-byte output
// while avoiding re-constructing one on every convertAmount() call.
const numberFormatterCache = new Map<string, Intl.NumberFormat>();

function getNumberFormatter(
  locale: string | undefined,
  options: Intl.NumberFormatOptions
): Intl.NumberFormat {
  const key = `${locale ?? 'default'}:${JSON.stringify(options)}`;
  let formatter = numberFormatterCache.get(key);
  if (!formatter) {
    formatter = new Intl.NumberFormat(locale, options);
    numberFormatterCache.set(key, formatter);
  }
  return formatter;
}

const AMOUNT_FORMAT_OPTIONS: Intl.NumberFormatOptions = {
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
};

// How long a cached (non-stale) rate may be reused between calls to fxService.getRate() before
// re-checking. Far shorter than fxService's own 1-hour staleness threshold, so this never delays
// an isStale flip in a way a user could notice; it just avoids a getRate() call (and the object
// allocation inside it) on every keystroke within the same short window.
const STALE_RECHECK_MS = 5000;

export const CurrencyProvider: React.FC<{ children: ReactNode; initialCurrency?: SupportedCurrency }> = ({
  children,
  initialCurrency = 'USD',
}) => {
  const [currency, setCurrency] = useState<SupportedCurrency>(initialCurrency);

  // Cache the last successful rate per currency for the lifetime of this provider, so repeated
  // keystrokes on an amount input don't redo the getRate() lookup/allocation on every render.
  // Re-read from fxService when the currency changes, or when the cached entry's own staleness
  // threshold may have newly elapsed (cheap timestamp check, not the lookup itself). fxService's
  // current getRate() is a synchronous in-memory read that always succeeds (no network call, no
  // failure path today), so there is nothing to invalidate on failure here.
  const rateCacheRef = React.useRef<{ currency: SupportedCurrency; data: FxRateData } | null>(null);

  const getCachedRate = (targetCurrency: SupportedCurrency): FxRateData => {
    const cached = rateCacheRef.current;
    if (
      cached &&
      cached.currency === targetCurrency &&
      !cached.data.isStale &&
      Date.now() - cached.data.timestamp <= STALE_RECHECK_MS
    ) {
      return cached.data;
    }
    const fresh = fxService.getRate(targetCurrency);
    rateCacheRef.current = { currency: targetCurrency, data: fresh };
    return fresh;
  };

  const convertAmount = (amountUsd: number) => {
    const rateData = getCachedRate(currency);
    const convertedAmount = amountUsd * rateData.rateToUsd;

    const formattedCanonical = `$${getNumberFormatter(undefined, AMOUNT_FORMAT_OPTIONS).format(amountUsd)} USDC`;

    const currencySymbolMap: Record<SupportedCurrency, string> = {
      USD: '$',
      NGN: '₦',
      KES: 'KSh ',
      ZAR: 'R ',
      GHS: 'GH₵ ',
    };

    const symbol = currencySymbolMap[currency];
    const formattedConverted = `${symbol}${getNumberFormatter(undefined, AMOUNT_FORMAT_OPTIONS).format(
      convertedAmount
    )} ${currency}`;

    return {
      convertedAmount,
      formattedCanonical,
      formattedConverted,
      rateData,
    };
  };

  return (
    <CurrencyContext.Provider value={{ currency, setCurrency, convertAmount }}>
      {children}
    </CurrencyContext.Provider>
  );
};

export const useCurrency = (): CurrencyContextType => {
  const context = useContext(CurrencyContext);
  if (!context) {
    throw new Error('useCurrency must be used within a CurrencyProvider');
  }
  return context;
};
