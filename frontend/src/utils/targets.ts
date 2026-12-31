/* A target as the target list serves it, and the byte and count
   formatters the sidebar and the Storage page share. */
import type { HealthRule } from "./health";

export interface Target {
  id: string;
  name: string;
  host: string;
  port: number;
  connected: boolean;
  /** A listening carrier (tcp-listen or udp) is bound; with `connected`
   *  false it is waiting for its target to dial in or be heard. */
  listening?: boolean;
  capabilities?: string[];
  /** Dashboard display policy served from this target's config. */
  health?: HealthRule[];
}

/** What a target's link is doing, read from the two flags the target
 *  list serves. `listening` is a bound carrier still waiting for its
 *  target; once the target is there the link is `connected`, whatever
 *  the carrier. */
export type LinkState = "connected" | "listening" | "down";

/** The one reading of a target's link flags. Every page that shows or
 *  acts on a link's state goes through this, so "connected" means the
 *  same thing in the sidebar, on each page and to the reconnect loop. */
export function linkState(
  target: { connected?: boolean; listening?: boolean } | null | undefined,
): LinkState {
  if (target?.connected) return "connected";
  if (target?.listening) return "listening";
  return "down";
}

/** Up from zenith's side, with or without a peer yet: a connect call
 *  would find the link up and change nothing. */
export function linkIsUp(
  target: { connected?: boolean; listening?: boolean } | null | undefined,
): boolean {
  return linkState(target) !== "down";
}

/** Format a byte count as a short human-readable string (e.g. "1.2 MB"). */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

/** Format a sample count compactly (1.2K, 3.4M). */
export function formatCount(n: number): string {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(1)}K`;
  return `${(n / 1_000_000).toFixed(1)}M`;
}
