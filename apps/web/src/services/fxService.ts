// FX rate service with a short-lived in-memory cache keyed by currency pair.

export interface FxRate {
  rate: number;
  timestamp: number;
}

interface CacheEntry {
  rate: number;
  timestamp: number;
  expiresAt: number;
}

const CACHE_TTL_MS = 3 * 60 * 1000; // 3 minutes

const rateCache = new Map<string, CacheEntry>();

function cacheKey(from: string, to: string): string {
  return `${from.toUpperCase()}:${to.toUpperCase()}`;
}

export function clearFxCache(): void {
  rateCache.clear();
}

export async function getFxRate(from: string, to: string): Promise<FxRate> {
  const key = cacheKey(from, to);
  const now = Date.now();
  const cached = rateCache.get(key);

  if (cached && cached.expiresAt > now) {
    return { rate: cached.rate, timestamp: cached.timestamp };
  }

  // Failed lookups must not be cached so the next call retries.
  const response = await fetch(
    `/api/fx/rate?from=${encodeURIComponent(from)}&to=${encodeURIComponent(to)}`
  );

  if (!response.ok) {
    throw new Error(`FX rate lookup failed for ${from}->${to}: ${response.status}`);
  }

  const data = (await response.json()) as { rate: number; timestamp?: number };
  const timestamp = data.timestamp ?? Date.now();

  rateCache.set(key, {
    rate: data.rate,
    timestamp,
    expiresAt: Date.now() + CACHE_TTL_MS,
  });

  return { rate: data.rate, timestamp };
}
