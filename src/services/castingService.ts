import { invoke } from "@tauri-apps/api/core";

export type CastingDeviceType = "chromecast" | "airplay" | "smartview" | "dlna";
export type CastingConnectionState =
  | "available"
  | "connecting"
  | "connected"
  | "disconnecting"
  | "error";

export interface CastingDevice {
  id: string;
  name: string;
  address?: string;
  port?: number;
  type: CastingDeviceType;
  connected: boolean;
  state?: CastingConnectionState;
  model?: string;
  lastSeen?: string;
}

export interface CastingSession {
  device: CastingDevice;
  mediaUrl: string;
  title?: string;
  contentType?: string;
  currentTime?: number;
  duration?: number;
  volume?: number;
  paused?: boolean;
}

const SESSION_STORAGE_KEY = "cinavault_casting_session";
const DEVICE_STORAGE_KEY = "cinavault_casting_devices";
// Cached discoveries go stale: a device seen hours ago may have left the
// network, so the cache is only trusted for ten minutes.
const DEVICE_CACHE_TTL_MS = 10 * 60 * 1000;

interface CachedDevices {
  savedAt: number;
  devices: CastingDevice[];
}

function isDesktopRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function assertDesktopRuntime(): void {
  if (!isDesktopRuntime()) {
    throw new Error("Casting is available in the installed desktop application.");
  }
}

function normalizeDevice(device: CastingDevice): CastingDevice {
  return {
    ...device,
    connected: Boolean(device.connected),
    state: device.state ?? (device.connected ? "connected" : "available"),
    lastSeen: device.lastSeen ?? new Date().toISOString(),
  };
}

function dedupeDevices(devices: CastingDevice[]): CastingDevice[] {
  const byId = new Map<string, CastingDevice>();
  for (const device of devices) {
    const normalized = normalizeDevice(device);
    const key =
      normalized.id ||
      `${normalized.type}:${normalized.address ?? "unknown"}:${normalized.port ?? ""}`;
    byId.set(key, normalized);
  }
  return [...byId.values()].sort((left, right) => left.name.localeCompare(right.name));
}

function readCachedDevices(): CastingDevice[] {
  try {
    const raw = localStorage.getItem(DEVICE_STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    // Current format: { savedAt, devices }. Entries older than the TTL
    // are dropped so a stale device list is never presented as live.
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      const cached = parsed as Partial<CachedDevices>;
      if (
        typeof cached.savedAt !== "number" ||
        Date.now() - cached.savedAt > DEVICE_CACHE_TTL_MS ||
        !Array.isArray(cached.devices)
      ) {
        return [];
      }
      return dedupeDevices(cached.devices as CastingDevice[]);
    }
    // Legacy format: a bare device array with no timestamp — untrusted.
    return [];
  } catch {
    return [];
  }
}

/** Devices cached by the last discovery, if still inside the TTL. */
export function getCachedCastingDevices(): CastingDevice[] {
  return readCachedDevices();
}

function cacheDevices(devices: CastingDevice[]): void {
  try {
    const payload: CachedDevices = { savedAt: Date.now(), devices };
    localStorage.setItem(DEVICE_STORAGE_KEY, JSON.stringify(payload));
  } catch {
    // Optional cache.
  }
}

export async function discoverCastingDevices(): Promise<CastingDevice[]> {
  if (!isDesktopRuntime()) return readCachedDevices();
  const devices = dedupeDevices(
    await invoke<CastingDevice[]>("discover_casting_devices"),
  );
  cacheDevices(devices);
  return devices;
}

export async function connectCastingDevice(
  device: CastingDevice,
): Promise<CastingDevice> {
  assertDesktopRuntime();
  const connected = normalizeDevice(
    await invoke<CastingDevice>("connect_casting_device", { device }),
  );
  const next = dedupeDevices([
    ...readCachedDevices().map((candidate) => ({
      ...candidate,
      connected: candidate.id === connected.id,
      state:
        candidate.id === connected.id
          ? ("connected" as const)
          : ("available" as const),
    })),
    connected,
  ]);
  cacheDevices(next);
  return connected;
}

export async function disconnectCastingDevice(
  device: CastingDevice,
): Promise<CastingDevice> {
  assertDesktopRuntime();
  const disconnected = normalizeDevice(
    await invoke<CastingDevice>("disconnect_casting_device", { device }),
  );
  cacheDevices(
    readCachedDevices().map((candidate) =>
      candidate.id === disconnected.id ? disconnected : candidate,
    ),
  );
  clearCastingSession();
  return disconnected;
}

export async function startCasting(session: CastingSession): Promise<string> {
  assertDesktopRuntime();
  const mediaUrl = session.mediaUrl.trim();
  if (!mediaUrl) throw new Error("Select media before starting playback.");

  const normalizedSession: CastingSession = {
    ...session,
    mediaUrl,
    volume: session.volume ?? 0.8,
    currentTime: session.currentTime ?? 0,
    paused: session.paused ?? false,
  };
  const result = await invoke<string>("start_casting", {
    session: normalizedSession,
  });
  saveCastingSession(normalizedSession);
  return result;
}

export async function updateCastingPlayback(
  patch: Partial<Pick<CastingSession, "currentTime" | "volume" | "paused">>,
): Promise<CastingSession | null> {
  assertDesktopRuntime();
  return enqueuePlaybackPatch(patch);
}

// Playback patches (seek/volume/pause) fire rapidly while scrubbing; they
// are debounced into one trailing IPC call per 250 ms window, coalescing
// the latest value of each field, instead of one IPC call per event.
const PLAYBACK_PATCH_DEBOUNCE_MS = 250;

type PlaybackPatch = Partial<
  Pick<CastingSession, "currentTime" | "volume" | "paused">
>;

let pendingPatch: PlaybackPatch | null = null;
let patchTimer: number | null = null;
let patchQueue: Array<{
  resolve: (value: CastingSession | null) => void;
  reject: (error: unknown) => void;
}> = [];

function flushPlaybackPatch(): void {
  patchTimer = null;
  const patch = pendingPatch;
  pendingPatch = null;
  const waiters = patchQueue;
  patchQueue = [];
  if (!patch) {
    for (const waiter of waiters) waiter.resolve(null);
    return;
  }
  void invoke<CastingSession>("update_casting_playback", { patch })
    .then((updated) => {
      saveCastingSession(updated);
      for (const waiter of waiters) waiter.resolve(updated);
    })
    .catch((error: unknown) => {
      for (const waiter of waiters) waiter.reject(error);
    });
}

function enqueuePlaybackPatch(
  patch: PlaybackPatch,
): Promise<CastingSession | null> {
  if (!getCastingSession()) return Promise.resolve(null);
  pendingPatch = { ...pendingPatch, ...patch };
  const promise = new Promise<CastingSession | null>((resolve, reject) => {
    patchQueue.push({ resolve, reject });
  });
  if (patchTimer !== null) window.clearTimeout(patchTimer);
  patchTimer = window.setTimeout(flushPlaybackPatch, PLAYBACK_PATCH_DEBOUNCE_MS);
  return promise;
}

export function getCastingSession(): CastingSession | null {
  try {
    const raw = localStorage.getItem(SESSION_STORAGE_KEY);
    return raw ? (JSON.parse(raw) as CastingSession) : null;
  } catch {
    return null;
  }
}

export function saveCastingSession(session: CastingSession): void {
  try {
    localStorage.setItem(SESSION_STORAGE_KEY, JSON.stringify(session));
  } catch {
    // Optional persistence.
  }
}

export function clearCastingSession(): void {
  try {
    localStorage.removeItem(SESSION_STORAGE_KEY);
  } catch {
    // Optional persistence.
  }
}
