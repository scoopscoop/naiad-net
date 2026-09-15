import { describe, it, expect } from 'vitest';
import {
  bitsForCrowd, crowdForBits, crowdStops, effectiveBits, pullBlockedByFloor, softCapBits,
  bytesPerLookup, CROWD_FLOOR, SERVER_FLOOR_BITS, MAX_BITS,
} from './crowd';

describe('crowd/bits conversion', () => {
  it('bigger crowd => fewer bits', () => {
    const N = 1_000_000_000;
    expect(bitsForCrowd(N, 1000)).toBeLessThan(bitsForCrowd(N, 10));
  });
  it('crowdForBits inverts bitsForCrowd within a power-of-two factor', () => {
    const N = 1_000_000_000;
    const bits = bitsForCrowd(N, 1000);
    const crowd = crowdForBits(N, bits);
    expect(crowd).toBeGreaterThanOrEqual(1000);
    expect(crowd).toBeLessThan(2000);
  });
  it('clamps to server floor and max bits', () => {
    expect(bitsForCrowd(1_000_000_000, 1e15)).toBe(SERVER_FLOOR_BITS);
    expect(bitsForCrowd(1_000_000_000, 1)).toBeLessThanOrEqual(MAX_BITS);
  });
  it('softCapBits gives crowd >= CROWD_FLOOR', () => {
    const N = 1_000_000_000;
    expect(crowdForBits(N, softCapBits(N))).toBeGreaterThanOrEqual(CROWD_FLOOR);
  });
  it('effectiveBits = min(advertised, ceiling)', () => {
    expect(effectiveBits(18, 24)).toBe(18);
    expect(effectiveBits(24, 18)).toBe(18);
    expect(effectiveBits(null, 20)).toBe(20);
  });
  it('effectiveBits: the ceiling always wins, even against a finer floor (#300)', () => {
    // The issue reproduction: a repo advertising the full 256-bit SHA-256
    // hash and a 256-bit floor must still never get more than the ceiling.
    expect(effectiveBits(256, 24)).toBe(24);
    expect(effectiveBits(24, 10)).toBe(10);       // ceiling finer than advertised => unchanged min
    expect(effectiveBits(null, 20)).toBe(20);
  });
  it('pullBlockedByFloor: true only when the floor exceeds the permitted width', () => {
    expect(pullBlockedByFloor(256, 24, 256)).toBe(true);   // floor demands more than the ceiling allows
    expect(pullBlockedByFloor(24, 20, 16)).toBe(false);    // floor at or below the permitted width
    expect(pullBlockedByFloor(24, 20, 20)).toBe(false);    // floor exactly at the permitted width
    expect(pullBlockedByFloor(24, 20, null)).toBe(false);  // no floor advertised
  });
  it('bytesPerLookup scales with crowd', () => {
    const N = 1_000_000_000;
    expect(bytesPerLookup(N, 18)).toBeGreaterThan(bytesPerLookup(N, 24)); // fewer bits = bigger crowd = more bytes
    expect(bytesPerLookup(N, 18)).toBe(crowdForBits(N, 18) * 300);
  });
});

describe('crowdStops', () => {
  it('the PTR-sized case (#241): floor 16 caps the crowd, two non-naked stops', () => {
    // 196.5M hashes, server floor 16 bits, advertised 24-bit buckets — the
    // shape that degenerated the old slider to two positions.
    const stops = crowdStops(196_500_000, 16, 24);
    expect(stops.map((s) => s.bits)).toEqual([16, 17, 18, 19, 20, 21, 22, 23, 24]);
    // Coarsest = server floor = the crowd cap (~3000); halves per bit.
    expect(stops[0].crowd).toBe(crowdForBits(196_500_000, 16));
    expect(stops[0].naked).toBe(false);
    expect(stops[1].naked).toBe(false); // ~1500 still >= CROWD_FLOOR
    expect(stops.filter((s) => !s.naked)).toHaveLength(2);
    // Advertised width bounds the fine end — no crowd-1 dead zone reachable.
    expect(stops.at(-1)!.crowd).toBeGreaterThan(1);
  });
  it('truncates after the first crowd-1 stop — no dead zone', () => {
    const stops = crowdStops(1000, SERVER_FLOOR_BITS, null);
    expect(stops.at(-1)!.crowd).toBe(1);
    expect(stops.filter((s) => s.crowd === 1)).toHaveLength(1);
  });
  it('advertised width below the floor clamps to a single stop', () => {
    const stops = crowdStops(1_000_000, 16, 12);
    expect(stops).toHaveLength(1);
    expect(stops[0].bits).toBe(16);
  });
  it('unknown count yields no stops', () => {
    expect(crowdStops(0, 16, 24)).toEqual([]);
  });
});
