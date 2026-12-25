import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { logServiceError, redactSensitive } from './logger';
import { RepaymentService } from './repaymentService';

describe('service logger', () => {
  let errorSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(() => {
    errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
  });

  afterEach(() => {
    errorSpy.mockRestore();
  });

  it('prefixes the log line with service name and operation', () => {
    logServiceError('RepaymentService', 'executeRepayment', new Error('boom'));

    expect(errorSpy).toHaveBeenCalledTimes(1);
    const line = String(errorSpy.mock.calls[0][0]);
    expect(line).toContain('RepaymentService');
    expect(line).toContain('executeRepayment');
    expect(line).toContain('boom');
  });

  it('redacts wallet addresses and transaction payloads', () => {
    const address = '0x1234567890abcdef1234567890abcdef12345678';
    const err = new Error(`failed for ${address} payload {"raw":"0xdeadbeef"}`);

    logServiceError('FundingService', 'deposit', err);

    const line = String(errorSpy.mock.calls[0][0]);
    expect(line).not.toContain(address);
    expect(line).not.toContain('0xdeadbeef');
    expect(line).toContain('FundingService');
    expect(line).toContain('deposit');
  });

  it('redacts sensitive values via redactSensitive', () => {
    const address = '0x1234567890abcdef1234567890abcdef12345678';
    const out = redactSensitive(`wallet ${address} secret=abc123`);
    expect(out).not.toContain(address);
    expect(out).not.toContain('abc123');
  });

  it('logs one line when RepaymentService.executeRepayment rejects with an invalid amount', async () => {
    const service = new RepaymentService();

    await expect(
      service.executeRepayment({ amount: -1 } as never)
    ).rejects.toThrow();

    expect(errorSpy).toHaveBeenCalledTimes(1);
    const line = String(errorSpy.mock.calls[0][0]);
    expect(line).toContain('RepaymentService');
    expect(line).toContain('executeRepayment');
    expect(line.toLowerCase()).toContain('amount');
  });
});