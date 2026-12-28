import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { msToDateInput } from '../src/components/SearchFilterBar';

describe('msToDateInput', () => {
  let savedTz: string | undefined;
  beforeEach(() => {
    savedTz = process.env.TZ;
    process.env.TZ = 'America/New_York';
  });
  afterEach(() => {
    if (savedTz === undefined) delete process.env.TZ;
    else process.env.TZ = savedTz;
  });

  it('accepts the epoch and ignores values outside the representable date range', () => {
    expect(msToDateInput(0, 'start')).toBe('1970-01-01');
    expect(msToDateInput(9_000_000_000_000_000, 'start')).toBe('');
  });

  it('shows local days, and the UTC day of searches saved before local days', () => {
    // Written now: local midnight / end of the local day.
    expect(msToDateInput(new Date('2026-03-10T00:00:00').getTime(), 'start')).toBe('2026-03-10');
    expect(msToDateInput(new Date('2026-03-10T23:59:59.999').getTime(), 'end')).toBe('2026-03-10');
    // Saved earlier as UTC midnight / 23:59 UTC.
    expect(msToDateInput(Date.parse('2026-03-10T00:00:00.000Z'), 'start')).toBe('2026-03-10');
    expect(msToDateInput(Date.parse('2026-03-10T23:59:59.999Z'), 'end')).toBe('2026-03-10');
    expect(msToDateInput(Date.parse('2026-03-10T23:59:00Z'), 'end')).toBe('2026-03-10');
  });
});
