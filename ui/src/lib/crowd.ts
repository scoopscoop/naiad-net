/**
 * Pure helpers translating a user-facing "cover crowd" (k-anonymity set: how
 * many files hide each hash you pull) to/from a bucket width in prefix bits,
 * plus a rough download estimate. Bits are the stored quantity
 * (max_query_bits); crowd is presentation only.
 */
export const CROWD_FLOOR = 1000;
export const SERVER_FLOOR_BITS = 8;
export const MAX_BITS = 256;
/** Rough average bytes per returned (hash, tags) entry. Tunable; approximate. */
export const EST_BYTES_PER_ENTRY = 300;

const log2 = (x: number) => Math.log(x) / Math.LN2;
const clamp = (n: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, n));

export function bitsForCrowd(count: number, desiredCrowd: number): number {
  if (count <= 0 || desiredCrowd <= 0) return SERVER_FLOOR_BITS;
  const raw = Math.floor(log2(count / desiredCrowd));
  return clamp(Number.isFinite(raw) ? raw : SERVER_FLOOR_BITS, SERVER_FLOOR_BITS, MAX_BITS);
}
export function crowdForBits(count: number, bits: number): number {
  return Math.max(1, Math.round(count / 2 ** bits));
}
/**
 * The width the client will actually emit, in prefix bits. The ceiling is a
 * bound on the client's *own* emitted precision that no repo can influence
 * (ADR 0001 §8) — a repo advertising a finer bucket than the ceiling allows
 * still only ever gets the ceiling's width. There used to be a third
 * `floor` parameter here (the repo's advertised `min_query_bits`) that could
 * push the result *above* the ceiling when the repo demanded a finer query
 * than the ceiling permits; that let a malicious repo advertise a 256-bit
 * floor and force the client to hand over the exact hash (#300). The floor
 * no longer has any say over the emitted width — see `pullBlockedByFloor`
 * for what happens when a repo's floor is finer than the ceiling allows.
 */
export function effectiveBits(advertised: number | null | undefined, ceiling: number): number {
  return advertised == null ? ceiling : Math.min(advertised, ceiling);
}

/**
 * True when a repo's floor refuses every width the ceiling would allow us to
 * send — i.e. the repo requires a query finer than we're willing to reveal,
 * so no request can go out at all. Per ADR 0001 §8 the ceiling is absolute:
 * when this is true the fix is not to widen the request but for the user to
 * explicitly raise the per-repo ceiling (accepting more exposure to this one
 * repo), never to let the floor do it silently (#300).
 */
export function pullBlockedByFloor(
  advertised: number | null | undefined,
  ceiling: number,
  floor?: number | null,
): boolean {
  return floor != null && floor > effectiveBits(advertised, ceiling);
}
export function softCapBits(count: number): number {
  return bitsForCrowd(count, CROWD_FLOOR);
}

/** One servable bucket width, presented as its cover crowd. */
export interface CrowdStop {
  bits: number;
  crowd: number;
  /** Below the privacy floor — reveals near-exact hashes (naked). */
  naked: boolean;
}

/**
 * The discrete widths a repo can actually serve, coarsest (biggest crowd)
 * first. Bit widths quantize the crowd by powers of two, so these stops — not
 * a continuous range — are the real choice set (#241). Bounded below by the
 * server floor (it refuses coarser) and above by the advertised width (finer
 * has no effect), and truncated after the first crowd-1 stop: every finer
 * width reads the same "≈ 1 file" and would be a dead zone.
 */
export function crowdStops(
  count: number,
  floorBits: number,
  advertisedBits?: number | null,
): CrowdStop[] {
  if (count <= 0) return [];
  const lo = clamp(floorBits, SERVER_FLOOR_BITS, MAX_BITS);
  const hi = clamp(advertisedBits ?? MAX_BITS, lo, MAX_BITS);
  const stops: CrowdStop[] = [];
  for (let bits = lo; bits <= hi; bits += 1) {
    const crowd = crowdForBits(count, bits);
    stops.push({ bits, crowd, naked: crowd < CROWD_FLOOR });
    if (crowd === 1) break;
  }
  return stops;
}
/** Approx bytes downloaded per single hash you look up: the whole bucket
 *  (~crowd entries) comes back. This is the "size per hash" estimate. */
export function bytesPerLookup(count: number, bits: number): number {
  return crowdForBits(count, bits) * EST_BYTES_PER_ENTRY;
}
export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 ** 2) return `${(n / 1024).toFixed(0)} KB`;
  if (n < 1024 ** 3) return `${(n / 1024 ** 2).toFixed(1)} MB`;
  return `${(n / 1024 ** 3).toFixed(2)} GB`;
}
