/**
 * Shared, dependency-free logger helper for the web app's service layer.
 *
 * Emits exactly one structured log line per caught error, prefixed with the
 * service name and operation name, and containing a sanitized error message.
 *
 * Sanitization rules:
 *  - Secrets (private keys, mnemonics, bearer tokens, API keys, passwords) are redacted.
 *  - Full wallet addresses (long hex / base58 strings) are truncated.
 *  - Raw transaction payloads (hex blobs, base64 blobs, JSON-ish payloads) are redacted.
 */

const REDACTED = '[REDACTED]';

/** Minimum length for a hex string to be treated as an address or payload. */
const HEX_ADDRESS_MIN = 32;
const HEX_PAYLOAD_MIN = 64;

/** Base58-ish address characters (excludes 0, O, I, l). */
const BASE58_ADDRESS_MIN = 32;

/** Patterns that indicate a secret value following a key name. */
const SECRET_KEY_PATTERN =
  /(private[_-]?key|secret|mnemonic|seed|passphrase|password|passwd|pwd|api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|token|authorization|bearer)\s*[:=]\s*["']?([^\s"',;]+)["']?/gi;

/** Bearer tokens in headers. */
const BEARER_PATTERN = /\bBearer\s+[A-Za-z0-9._~+/=-]+/gi;

/** Long hex strings (addresses or raw payloads). */
const HEX_PATTERN = /\b(0x)?[0-9a-fA-F]{32,}\b/g;

/** Long base58-ish strings (addresses). */
const BASE58_PATTERN = /\b[1-9A-HJ-NP-Za-km-z]{32,}\b/g;

/** Long base64-ish blobs (raw payloads). */
const BASE64_PATTERN = /\b[A-Za-z0-9+/]{64,}={0,2}\b/g;

/** JSON-ish payload fragments. */
const JSON_PAYLOAD_PATTERN = /\{[\s\S]*\}/g;

function truncateAddress(value: string): string {
  if (value.length <= 12) {
    return value;
  }
  return `${value.slice(0, 6)}…${value.slice(-4)}`;
}

function redactHex(value: string): string {
  const raw = value.startsWith('0x') || value.startsWith('0X') ? value.slice(2) : value;
  if (raw.length >= HEX_PAYLOAD_MIN) {
    return REDACTED;
  }
  if (raw.length >= HEX_ADDRESS_MIN) {
    return truncateAddress(value);
  }
  return value;
}

/**
 * Sanitize an arbitrary string so it is safe to log.
 */
export function sanitizeLogMessage(input: string): string {
  if (!input) {
    return '';
  }

  let out = input;

  // Redact key/value secrets first so their values don't get partially matched later.
  out = out.replace(SECRET_KEY_PATTERN, (_match, key: string) => `${key}=${REDACTED}`);
  out = out.replace(BEARER_PATTERN, `Bearer ${REDACTED}`);

  // Redact raw JSON-ish payloads.
  out = out.replace(JSON_PAYLOAD_PATTERN, REDACTED);

  // Redact long base64 blobs.
  out = out.replace(BASE64_PATTERN, REDACTED);

  // Truncate or redact hex strings (addresses vs payloads).
  out = out.replace(HEX_PATTERN, (match) => redactHex(match));

  // Truncate base58-ish addresses.
  out = out.replace(BASE58_PATTERN, (match) => truncateAddress(match));

  return out;
}

function extractErrorMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message || error.name || 'Unknown error';
  }
  if (typeof error === 'string') {
    return error;
  }
  if (error && typeof error === 'object') {
    const maybe = error as { message?: unknown; code?: unknown };
    const parts: string[] = [];
    if (typeof maybe.message === 'string' && maybe.message) {
      parts.push(maybe.message);
    }
    if (typeof maybe.code === 'string' || typeof maybe.code === 'number') {
      parts.push(`code=${String(maybe.code)}`);
    }
    if (parts.length > 0) {
      return parts.join(' ');
    }
  }
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/**
 * Log a service-layer error.
 *
 * Emits exactly one structured log line containing the service name,
 * operation name, and a sanitized error message.
 *
 * @param service   Name of the service (e.g. "fundingService").
 * @param operation Name of the operation/call that failed (e.g. "createFunding").
 * @param error     The caught error.
 */
export function logServiceError(service: string, operation: string, error: unknown): void {
  const message = sanitizeLogMessage(extractErrorMessage(error));
  const line = `[${service}] ${operation} failed: ${message}`;
  // eslint-disable-next-line no-console
  console.error(line);
}

export default logServiceError;