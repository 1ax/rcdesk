// Client-side clipboard sync (slice 2.5c): mirrors the system clipboard
// between the browser and the host over the `control` (host -> client) and
// `input` (client -> host) channels -- see `proto::control::ControlMessage`
// and `proto::input::InputMessage`'s `ClipboardText` variants for the wire
// contract and why the two directions travel on different channels.
//
// No DOM access here: every browser API this needs (`navigator.clipboard`,
// `setTimeout`, sending on a data channel, showing a note) is injected via
// `ClipboardBridgeDeps`, so this stays unit testable under vitest's `node`
// environment (see `input.ts`'s `RectLike` for the same pattern applied
// elsewhere in this codebase). `app.ts` wires the real dependencies.

import type { InputMessage } from "./generated/InputMessage";

/** Matches `host::clipboard::MAX_CLIPBOARD_BYTES` -- text larger than this,
 * in either direction, is never sent or written (see `exceedsLimit`). */
export const MAX_CLIPBOARD_BYTES = 200_000;
export const MAX_CLIPBOARD_IMAGE_BYTES = 16 * 1024 * 1024;
const CLIPBOARD_IMAGE_CHUNK_BYTES = 512;

const encoder = new TextEncoder();

/** UTF-8 byte length of `text`, the same unit `MAX_CLIPBOARD_BYTES` counts
 * in (the host measures serialized UTF-8 bytes, not JS UTF-16 code units). */
export function utf8Length(text: string): number {
  return encoder.encode(text).length;
}

/** Whether `text` is too large to sync (see `MAX_CLIPBOARD_BYTES`). */
export function exceedsLimit(text: string): boolean {
  return utf8Length(text) > MAX_CLIPBOARD_BYTES;
}

/** The fields of a `KeyboardEvent` `isPasteShortcut`/`isCopyShortcut` need --
 * a real `KeyboardEvent` satisfies this structurally, so callers pass it
 * straight through with no cast (see `input.ts`'s `onKeyDown`). */
export interface ShortcutKeyEvent {
  code: string;
  metaKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  repeat: boolean;
}

export function isPasteChord(e: Omit<ShortcutKeyEvent, "repeat">): boolean {
  return (e.metaKey || e.ctrlKey) && e.code === "KeyV" && !e.altKey;
}

/** Whether `e` is the paste shortcut (Cmd+V on macOS, Ctrl+V elsewhere) that
 * gates the key queue in `input.ts` -- see `ClipboardBridge.syncBeforePaste`. */
export function isPasteShortcut(e: ShortcutKeyEvent): boolean {
  return isPasteChord(e) && !e.repeat;
}

/** Whether `e` is a copy/cut shortcut (Cmd/Ctrl+C or Cmd/Ctrl+X) -- in
 * Safari this arms the deferred `ClipboardItem` write (see
 * `ClipboardBridge.beginDeferredCopy`). */
export function isCopyShortcut(e: ShortcutKeyEvent): boolean {
  return (e.metaKey || e.ctrlKey) && (e.code === "KeyC" || e.code === "KeyX") && !e.altKey && !e.repeat;
}

/** Whether `userAgent` looks like Safari (not Chrome/Chromium and not one of
 * the other browsers whose UA also contains "Safari" as a compatibility
 * token, e.g. Chrome on iOS/Android). Only Safari needs the deferred
 * `ClipboardItem` write in `beginDeferredCopy` -- see that method's doc
 * comment for why. */
export function isSafari(userAgent: string): boolean {
  return /Safari/.test(userAgent) && !/Chrome|Chromium|CriOS|FxiOS|Android|Edg/.test(userAgent);
}

/** How long `syncBeforePaste` waits for `readText()` (e.g. Safari's
 * "Paste" permission prompt) before giving up and letting the queued key
 * events through without a `clipboard_text`. */
const PASTE_READ_TIMEOUT_MS = 10_000;

/** How long a deferred Safari copy (`beginDeferredCopy`) waits for the
 * host's next `clipboard_text` before the `ClipboardItem` write is left to
 * reject (see that method's doc comment). */
const DEFERRED_COPY_TIMEOUT_MS = 3_000;

/** Note shown when the host's text lands in the local clipboard (slice E4);
 * not shown for a Safari deferred copy, where the user pressed copy. */
const HOST_CLIPBOARD_NOTE = "Буфер обновлён с хоста";
const CLIENT_CLIPBOARD_NOTE = "Буфер телефона отправлен на хост";

/** localStorage key of the clipboard-sync opt-in (slice E4). */
export const CLIPBOARD_SYNC_STORAGE_KEY = "rcdesk.clipboardSync";

/** Whether clipboard sync is enabled. Off by default: auto-sync would send
 * every local copy (password-manager entries included) to the host, so the
 * user turns it on explicitly (slice E4). Only "1" means on; a throwing
 * storage means off. */
export function loadClipboardSyncSetting(storage: Pick<Storage, "getItem">): boolean {
  try {
    return storage.getItem(CLIPBOARD_SYNC_STORAGE_KEY) === "1";
  } catch {
    return false;
  }
}

/** Saves `enabled`, silently doing nothing if `storage` throws. */
export function saveClipboardSyncSetting(storage: Pick<Storage, "setItem">, enabled: boolean): void {
  try {
    storage.setItem(CLIPBOARD_SYNC_STORAGE_KEY, enabled ? "1" : "0");
  } catch {
    // Ignored: the choice simply won't survive a reload.
  }
}

type TimeoutHandle = ReturnType<typeof setTimeout>;

/** Browser/transport dependencies `ClipboardBridge` needs, injected so it
 * stays testable without a DOM (see this file's header comment).
 * `writeDeferred` is only provided in Safari (see `beginDeferredCopy`) --
 * elsewhere `beginDeferredCopy` is a no-op. */
export interface ClipboardBridgeDeps {
  writeText(text: string): Promise<void>;
  readText(): Promise<string>;
  writeImage?(blob: Blob): Promise<void>;
  readImage?(): Promise<Blob | null>;
  writeDeferred?(blob: Promise<Blob>): Promise<void>;
  send(msg: InputMessage): void;
  notify(note: string): void;
  setTimeout(handler: () => void, ms: number): TimeoutHandle;
  clearTimeout(handle: TimeoutHandle): void;
}

/** A deferred Safari copy armed by `beginDeferredCopy`, resolved by the next
 * `onHostText` or rejected by its own timeout. */
interface DeferredCopy {
  resolve(blob: Blob): void;
  reject(err: Error): void;
  timeoutHandle: TimeoutHandle;
}

/** Warns (length only, never content) and shows a note about a clipboard
 * text too large to sync (decision 5, slice 2.5c). */
function warnTooLarge(deps: Pick<ClipboardBridgeDeps, "notify">, text: string): void {
  const bytes = utf8Length(text);
  console.warn(`clipboard text too large to sync (${bytes} bytes)`);
  deps.notify(`Буфер обмена слишком большой для синхронизации (${Math.round(bytes / 1024)} КБ)`);
}

function encodeBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary);
}

async function imageKey(bytes: ArrayBuffer): Promise<string> {
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/**
 * Mirrors the clipboard between this browser and the host for one session.
 * See the doc comments on individual methods, and the decisions in the
 * slice 2.5c prompt, for the exact rules each one follows.
 */
export class ClipboardBridge {
  private readonly deps: ClipboardBridgeDeps;
  /** Last text this bridge wrote into the local clipboard (from the host)
   * or sent to the host (from the local clipboard) -- suppresses the echo
   * a write can cause via `clipboardchange` (decision 4). */
  private lastText: string | null = null;
  /** A host text this bridge failed to write (no focus/permission yet),
   * retried on the next `onFocusOrGesture`. A newer host text simply
   * replaces this. */
  private pendingHostText: string | null = null;
  private pendingHostImage: Blob | null = null;
  private incomingImage: { id: number; size: number; chunks: string[]; bytes: number } | null = null;
  private nextImageId = 1;
  private lastImageKey: string | null = null;
  private deferredCopy: DeferredCopy | null = null;

  constructor(deps: ClipboardBridgeDeps) {
    this.deps = deps;
  }

  /** host -> client: the host's clipboard text changed. If a Safari
   * deferred copy is waiting (see `beginDeferredCopy`), the text feeds it
   * instead of the local clipboard directly; otherwise it's written with
   * `writeText`, falling back to `pendingHostText` on failure (decision 1). */
  onHostText(text: string): void {
    if (exceedsLimit(text)) {
      warnTooLarge(this.deps, text);
      return;
    }

    this.pendingHostImage = null;
    this.lastImageKey = null;
    if (this.deferredCopy) {
      const { resolve, timeoutHandle } = this.deferredCopy;
      this.deps.clearTimeout(timeoutHandle);
      this.deferredCopy = null;
      resolve(new Blob([text], { type: "text/plain" }));
      this.lastText = text;
      return;
    }

    this.deps
      .writeText(text)
      .then(() => {
        this.lastText = text;
        this.pendingHostText = null;
        // Slice E4: tell the user their clipboard was replaced by the host.
        this.deps.notify(HOST_CLIPBOARD_NOTE);
      })
      .catch(() => {
        this.pendingHostText = text;
      });
  }

  /** `window` gained focus, or a user gesture landed on the page: retry any
   * text that failed to write earlier (decision 1c). */
  onFocusOrGesture(): void {
    const text = this.pendingHostText;
    if (text !== null) {
      this.pendingHostText = null;
      this.deps
        .writeText(text)
        .then(() => {
          this.lastText = text;
          this.deps.notify(HOST_CLIPBOARD_NOTE);
        })
        .catch(() => {
          this.pendingHostText = text;
        });
      return;
    }
    const image = this.pendingHostImage;
    if (image && this.deps.writeImage) {
      this.pendingHostImage = null;
      this.deps
        .writeImage(image)
        .then(() => this.deps.notify(HOST_CLIPBOARD_NOTE))
        .catch(() => {
          this.pendingHostImage = image;
        });
    }
  }

  onHostImageStart(id: number, size: number): void {
    this.incomingImage = Number.isInteger(size) && size > 0 && size <= MAX_CLIPBOARD_IMAGE_BYTES
      ? { id, size, chunks: [], bytes: 0 }
      : null;
  }

  onHostImageChunk(id: number, data: string): void {
    const image = this.incomingImage;
    if (!image || image.id !== id || data.length > CLIPBOARD_IMAGE_CHUNK_BYTES * 4 / 3 + 4) {
      this.incomingImage = null;
      return;
    }
    image.chunks.push(data);
    image.bytes += data.length * 3 / 4;
    if (image.bytes > image.size * 4 / 3 + 4) this.incomingImage = null;
  }

  onHostImageEnd(id: number): void {
    const image = this.incomingImage;
    this.incomingImage = null;
    if (!image || image.id !== id) return;
    let bytes: Uint8Array;
    try {
      const decoded = image.chunks.map((chunk) => Uint8Array.from(atob(chunk), (c) => c.charCodeAt(0)));
      const size = decoded.reduce((sum, chunk) => sum + chunk.length, 0);
      if (size !== image.size) return;
      bytes = new Uint8Array(size);
      let offset = 0;
      for (const chunk of decoded) {
        bytes.set(chunk, offset);
        offset += chunk.length;
      }
    } catch {
      return;
    }
    const blob = new Blob([bytes.buffer as ArrayBuffer], { type: "image/png" });
    this.pendingHostText = null;
    this.lastText = null;
    if (!this.deps.writeImage) return;
    void imageKey(bytes.buffer as ArrayBuffer).then((key) => {
      this.lastImageKey = key;
      return this.deps.writeImage!(blob);
    }).then(() => {
      this.pendingHostImage = null;
      this.deps.notify(HOST_CLIPBOARD_NOTE);
    }).catch(() => {
      this.pendingHostImage = blob;
    });
  }

  /** Safari only (decision 3): called synchronously from within the
   * Cmd/Ctrl+C or +X keydown handler (a user gesture, required for
   * `navigator.clipboard.write`). Arms a `ClipboardItem` whose blob resolves
   * once the *next* `clipboard_text` arrives from the host (the host
   * applied the forwarded key first, so its clipboard now holds the copied
   * text) -- or rejects after `DEFERRED_COPY_TIMEOUT_MS` if nothing arrives.
   * A no-op when `deps.writeDeferred` wasn't provided (i.e. not Safari). */
  beginDeferredCopy(): void {
    if (!this.deps.writeDeferred) return;

    let resolveBlob!: (blob: Blob) => void;
    let rejectBlob!: (err: Error) => void;
    const blobPromise = new Promise<Blob>((resolve, reject) => {
      resolveBlob = resolve;
      rejectBlob = reject;
    });

    const entry: DeferredCopy = {
      resolve: resolveBlob,
      reject: rejectBlob,
      timeoutHandle: this.deps.setTimeout(() => {
        if (this.deferredCopy === entry) this.deferredCopy = null;
        rejectBlob(new Error("clipboard copy timed out waiting for host"));
      }, DEFERRED_COPY_TIMEOUT_MS),
    };
    this.deferredCopy = entry;

    void this.deps.writeDeferred(blobPromise).catch(() => {
      // The write itself failing (e.g. the blob promise above rejected, or
      // Safari denied it) leaves nothing else to do -- the copy just
      // doesn't land in the system clipboard.
    });
  }

  /** Reads the local clipboard and, if it holds new, non-empty,
   * within-limit text, sends it to the host -- used both before forwarding
   * a paste shortcut (decision 2a) and on `clipboardchange` (decision 2b,
   * via `onLocalClipboardChange`). Never rejects. */
  private async trySyncClipboardText(noteOnSend = false, force = false, textFirst = false): Promise<void> {
    const syncText = async (): Promise<void> => {
      const text = await this.deps.readText();
      if (text.length === 0) return;
      if (exceedsLimit(text)) {
        warnTooLarge(this.deps, text);
        return;
      }
      if (!force && text === this.lastText) return;
      this.deps.send({ type: "clipboard_text", text });
      this.lastText = text;
      this.lastImageKey = null;
      if (noteOnSend) this.deps.notify(CLIENT_CLIPBOARD_NOTE);
    };
    // Safari requires readText() to start directly inside the Cmd+V gesture.
    // Awaiting clipboard.read() for an image first can consume that activation.
    if (textFirst) return syncText();
    if (this.deps.readImage) {
      const image = await this.deps.readImage().catch(() => null);
      if (image) {
        if (image.size === 0 || image.size > MAX_CLIPBOARD_IMAGE_BYTES) {
          this.deps.notify("Изображение в буфере слишком большое для синхронизации");
          return;
        }
        const bytes = await image.arrayBuffer();
        const key = await imageKey(bytes);
        if (!force && key === this.lastImageKey) return;
        const id = this.nextImageId++;
        this.deps.send({ type: "clipboard_image_start", id, size: image.size });
        for (let offset = 0; offset < bytes.byteLength; offset += CLIPBOARD_IMAGE_CHUNK_BYTES) {
          const data = encodeBase64(new Uint8Array(bytes, offset,
            Math.min(CLIPBOARD_IMAGE_CHUNK_BYTES, bytes.byteLength - offset)));
          this.deps.send({ type: "clipboard_image_chunk", id, data });
        }
        this.deps.send({ type: "clipboard_image_end", id });
        this.lastImageKey = key;
        this.lastText = null;
        if (noteOnSend) this.deps.notify(CLIENT_CLIPBOARD_NOTE);
        return;
      }
    }
    await syncText();
  }

  /** client -> host on the user's explicit or implicit request (slice H5-9:
   * the phone has no `clipboardchange` and no paste shortcut): reads the local
   * clipboard inside a user gesture -- iOS shows its own "Paste" prompt -- and
   * sends new text to the host, telling the user when it did. Never rejects;
   * a refused read is silent. */
  syncFromClient(): Promise<void> {
    return this.trySyncClipboardText(true).catch(() => undefined);
  }

  /** client -> host, before forwarding a Cmd/Ctrl+V keydown (decision 2a):
   * resolves once the local clipboard has been read and, if needed, sent to
   * the host -- or after `PASTE_READ_TIMEOUT_MS`, or on any `readText`
   * error, whichever comes first. Never rejects (the caller -- `input.ts`'s
   * key gate -- just needs to know when it's safe to flush the queued keys). */
  syncBeforePaste(): Promise<void> {
    return new Promise<void>((resolve) => {
      let settled = false;
      const finish = (): void => {
        if (settled) return;
        settled = true;
        this.deps.clearTimeout(timeoutHandle);
        resolve();
      };
      const timeoutHandle = this.deps.setTimeout(finish, PASTE_READ_TIMEOUT_MS);
      // Sent even when equal to `lastText`: the host clipboard may have
      // changed since without telling us (files or an image copied there),
      // and the host itself skips a write that would change nothing.
      this.trySyncClipboardText(false, true, true)
        .catch(() => {
          // readText() rejected (e.g. no permission) -- proceed without a
          // clipboard_text, same as a timeout.
        })
        .then(finish);
    });
  }

  /** The host clipboard now holds something other than the last text
   * (e.g. files copied there, announced as a download offer): the same
   * local text must be sent again on the next sync. */
  forgetLastText(): void {
    this.lastText = null;
    this.lastImageKey = null;
  }

  /** client -> host, on the browser's `clipboardchange` event (decision 2b,
   * Chrome-only -- `app.ts` only listens for it where the event exists). */
  onLocalClipboardChange(): Promise<void> {
    return this.trySyncClipboardText().catch(() => {
      // Same reasoning as `syncBeforePaste`'s catch: nothing to do.
    });
  }
}
