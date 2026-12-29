import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Mock } from "vitest";
import {
  ClipboardBridge,
  CLIPBOARD_SYNC_STORAGE_KEY,
  MAX_CLIPBOARD_BYTES,
  loadClipboardSyncSetting,
  saveClipboardSyncSetting,
  exceedsLimit,
  isCopyShortcut,
  isPasteShortcut,
  isSafari,
  utf8Length,
} from "./clipboard";
import type { ClipboardBridgeDeps } from "./clipboard";
import type { InputMessage } from "./generated/InputMessage";

describe("isSafari", () => {
  it("recognizes Safari 26 on macOS", () => {
    const ua =
      "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
    expect(isSafari(ua)).toBe(true);
  });

  it("rejects Chrome 153 on macOS", () => {
    const ua =
      "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36";
    expect(isSafari(ua)).toBe(false);
  });

  it("rejects Chrome on Windows", () => {
    const ua =
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36";
    expect(isSafari(ua)).toBe(false);
  });

  it("rejects Edge", () => {
    const ua =
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.0.0";
    expect(isSafari(ua)).toBe(false);
  });

  it("rejects Chrome on iOS (CriOS)", () => {
    const ua =
      "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/119.0.6045.66 Mobile/15E148 Safari/604.1";
    expect(isSafari(ua)).toBe(false);
  });
});

describe("isPasteShortcut", () => {
  it("accepts Cmd+V", () => {
    expect(isPasteShortcut({ code: "KeyV", metaKey: true, ctrlKey: false, altKey: false, repeat: false })).toBe(
      true,
    );
  });

  it("accepts Ctrl+V", () => {
    expect(isPasteShortcut({ code: "KeyV", metaKey: false, ctrlKey: true, altKey: false, repeat: false })).toBe(
      true,
    );
  });

  it("rejects with Alt held", () => {
    expect(isPasteShortcut({ code: "KeyV", metaKey: true, ctrlKey: false, altKey: true, repeat: false })).toBe(
      false,
    );
  });

  it("rejects an auto-repeat", () => {
    expect(isPasteShortcut({ code: "KeyV", metaKey: true, ctrlKey: false, altKey: false, repeat: true })).toBe(
      false,
    );
  });

  it("rejects a different key", () => {
    expect(isPasteShortcut({ code: "KeyC", metaKey: true, ctrlKey: false, altKey: false, repeat: false })).toBe(
      false,
    );
  });
});

describe("isCopyShortcut", () => {
  it("accepts Cmd+C", () => {
    expect(isCopyShortcut({ code: "KeyC", metaKey: true, ctrlKey: false, altKey: false, repeat: false })).toBe(
      true,
    );
  });

  it("accepts Ctrl+X", () => {
    expect(isCopyShortcut({ code: "KeyX", metaKey: false, ctrlKey: true, altKey: false, repeat: false })).toBe(
      true,
    );
  });

  it("rejects with Alt held", () => {
    expect(isCopyShortcut({ code: "KeyC", metaKey: true, ctrlKey: false, altKey: true, repeat: false })).toBe(
      false,
    );
  });

  it("rejects an auto-repeat", () => {
    expect(isCopyShortcut({ code: "KeyC", metaKey: true, ctrlKey: false, altKey: false, repeat: true })).toBe(
      false,
    );
  });
});

describe("utf8Length / exceedsLimit", () => {
  it("counts ASCII as one byte per character", () => {
    expect(utf8Length("hello")).toBe(5);
    expect(exceedsLimit("hello")).toBe(false);
  });

  it("counts a 4-byte UTF-8 character (emoji) correctly, distinct from JS string length", () => {
    expect("😀".length).toBe(2); // UTF-16 code units
    expect(utf8Length("😀")).toBe(4);
  });

  it("does not exceed at exactly MAX_CLIPBOARD_BYTES", () => {
    const text = "a".repeat(MAX_CLIPBOARD_BYTES);
    expect(exceedsLimit(text)).toBe(false);
  });

  it("exceeds at MAX_CLIPBOARD_BYTES + 1", () => {
    const text = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    expect(exceedsLimit(text)).toBe(true);
  });
});

/** Lets any already-queued microtasks (e.g. a rejected `writeText()`'s
 * `.catch` handler inside `onHostText`) run before the test continues --
 * `await`ing a macrotask guarantees the microtask queue drained first. */
function flushMicrotasks(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

function bytesToBase64(bytes: Uint8Array): string {
  return btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join(""));
}

function base64ToBytes(value: string): Uint8Array {
  return Uint8Array.from(atob(value), (char) => char.charCodeAt(0));
}

/** `ClipboardBridgeDeps`, but with every field a test might assert on typed
 * as a mock -- `makeDeps`'s return type. Keeping these typed as
 * `ReturnType<typeof vi.fn>` from the start (rather than widening through a
 * generic `Partial<ClipboardBridgeDeps>` override) is what lets a test both
 * override a field with its own `vi.fn()` and assert on it afterwards. */
interface MockClipboardDeps extends ClipboardBridgeDeps {
  writeText: Mock<(text: string) => Promise<void>>;
  readText: Mock<() => Promise<string>>;
  writeDeferred?: Mock<(blob: Promise<Blob>) => Promise<void>>;
  writeImage?: Mock<(blob: Blob) => Promise<void>>;
  readImage?: Mock<() => Promise<Blob | null>>;
  send: Mock<(msg: InputMessage) => void>;
  notify: Mock<(note: string) => void>;
}

/** Builds a `ClipboardBridgeDeps` with controllable mocks, defaulting
 * `setTimeout`/`clearTimeout` to the (possibly faked, see individual tests)
 * globals -- matches how `app.ts` wires the real dependencies. */
function makeDeps(overrides: Partial<MockClipboardDeps> = {}): MockClipboardDeps {
  return {
    writeText: vi.fn().mockResolvedValue(undefined),
    readText: vi.fn().mockResolvedValue(""),
    send: vi.fn(),
    notify: vi.fn(),
    setTimeout: (handler: () => void, ms: number) => setTimeout(handler, ms),
    clearTimeout: (handle) => clearTimeout(handle),
    ...overrides,
  };
}

describe("ClipboardBridge.onHostText", () => {
  it("writes the text to the local clipboard on success", async () => {
    const deps = makeDeps();
    const bridge = new ClipboardBridge(deps);

    bridge.onHostText("hello from host");
    await vi.waitFor(() => expect(deps.writeText).toHaveBeenCalledWith("hello from host"));
  });

  it("shows a note after a successful write (slice E4)", async () => {
    const deps = makeDeps();
    const bridge = new ClipboardBridge(deps);
    bridge.onHostText("hello");
    await vi.waitFor(() => expect(deps.notify).toHaveBeenCalledWith("Буфер обновлён с хоста"));
  });

  it("shows no note when the write fails, but one after the deferred retry (slice E4)", async () => {
    const writeText = vi.fn().mockRejectedValueOnce(new Error("no focus")).mockResolvedValue(undefined);
    const deps = makeDeps({ writeText });
    const bridge = new ClipboardBridge(deps);
    bridge.onHostText("t");
    await flushMicrotasks();
    expect(deps.notify).not.toHaveBeenCalled();
    bridge.onFocusOrGesture();
    await flushMicrotasks();
    expect(deps.notify).toHaveBeenCalledWith("Буфер обновлён с хоста");
  });

  it("falls back to pending and retries on the next focus/gesture when writeText fails", async () => {
    const writeText = vi.fn().mockRejectedValueOnce(new Error("NotAllowedError")).mockResolvedValue(undefined);
    const deps = makeDeps({ writeText });
    const bridge = new ClipboardBridge(deps);

    bridge.onHostText("host text");
    await flushMicrotasks();
    expect(writeText).toHaveBeenCalledTimes(1);

    bridge.onFocusOrGesture();
    await flushMicrotasks();
    expect(writeText).toHaveBeenCalledTimes(2);
    expect(writeText).toHaveBeenLastCalledWith("host text");
  });

  it("a new pending host text replaces an older, not-yet-flushed one", async () => {
    const writeText = vi
      .fn()
      .mockRejectedValueOnce(new Error("no focus"))
      .mockRejectedValueOnce(new Error("no focus"))
      .mockResolvedValue(undefined);
    const deps = makeDeps({ writeText });
    const bridge = new ClipboardBridge(deps);

    bridge.onHostText("first");
    await flushMicrotasks();
    expect(writeText).toHaveBeenCalledTimes(1);
    bridge.onHostText("second");
    await flushMicrotasks();
    expect(writeText).toHaveBeenCalledTimes(2);

    bridge.onFocusOrGesture();
    await flushMicrotasks();
    expect(writeText).toHaveBeenCalledTimes(3);
    expect(writeText).toHaveBeenLastCalledWith("second");
  });

  it("drops text over the limit without writing, and shows a note", () => {
    const deps = makeDeps();
    const bridge = new ClipboardBridge(deps);
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    const big = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    bridge.onHostText(big);

    expect(deps.writeText).not.toHaveBeenCalled();
    expect(deps.notify).toHaveBeenCalledWith(expect.stringContaining("слишком большой"));
    expect(warnSpy.mock.calls[0]?.join(" ")).not.toContain(big);
    warnSpy.mockRestore();
  });
});

describe("ClipboardBridge deferred Safari copy", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("feeds the next host text to the deferred blob instead of calling writeText", async () => {
    let capturedBlobPromise: Promise<Blob> | null = null;
    const writeDeferred = vi.fn().mockImplementation((blob: Promise<Blob>) => {
      capturedBlobPromise = blob;
      return Promise.resolve();
    });
    const deps = makeDeps({ writeDeferred });
    const bridge = new ClipboardBridge(deps);

    bridge.beginDeferredCopy();
    expect(writeDeferred).toHaveBeenCalledTimes(1);

    bridge.onHostText("copied text");
    expect(deps.writeText).not.toHaveBeenCalled();

    expect(capturedBlobPromise).not.toBeNull();
    const blob = await capturedBlobPromise!;
    const text = await blob.text();
    expect(text).toBe("copied text");
    // Slice E4: the user pressed copy themselves -- no "updated" note.
    expect(deps.notify).not.toHaveBeenCalled();
  });

  it("rejects the deferred blob after 3s when no host text arrives", async () => {
    let capturedBlobPromise: Promise<Blob> | null = null;
    const writeDeferred = vi.fn().mockImplementation((blob: Promise<Blob>) => {
      capturedBlobPromise = blob;
      return Promise.resolve();
    });
    const deps = makeDeps({ writeDeferred });
    const bridge = new ClipboardBridge(deps);

    bridge.beginDeferredCopy();
    const assertion = expect(capturedBlobPromise).rejects.toThrow();

    await vi.advanceTimersByTimeAsync(3000);
    await assertion;
  });

  it("is a no-op when writeDeferred isn't provided (non-Safari)", () => {
    const deps = makeDeps();
    const bridge = new ClipboardBridge(deps);

    expect(() => bridge.beginDeferredCopy()).not.toThrow();
    bridge.onHostText("plain host text");
    // Falls through to the normal writeText path since no deferred copy was armed.
    expect(deps.writeText).toHaveBeenCalledWith("plain host text");
  });
});

describe("ClipboardBridge.syncBeforePaste", () => {
  it("sends the local clipboard text when it differs from lastText", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("clipboard contents") });
    const bridge = new ClipboardBridge(deps);

    await bridge.syncBeforePaste();

    expect(deps.send).toHaveBeenCalledWith({ type: "clipboard_text", text: "clipboard contents" } satisfies InputMessage);
  });

  it("reads text before attempting an image read during the paste gesture", async () => {
    const calls: string[] = [];
    const deps = makeDeps({
      readText: vi.fn().mockImplementation(async () => {
        calls.push("text");
        return "Safari clipboard";
      }),
      readImage: vi.fn().mockImplementation(async () => {
        calls.push("image");
        return null;
      }),
    });
    const bridge = new ClipboardBridge(deps);

    await bridge.syncBeforePaste();

    expect(calls).toEqual(["text"]);
    expect(deps.readImage).not.toHaveBeenCalled();
    expect(deps.send).toHaveBeenCalledWith({ type: "clipboard_text", text: "Safari clipboard" });
  });

  it("sends even when the text matches lastText (host clipboard may have changed since)", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("same text") });
    const bridge = new ClipboardBridge(deps);

    await bridge.syncBeforePaste();
    await bridge.syncBeforePaste();

    expect(deps.send).toHaveBeenCalledTimes(2);
    expect(deps.send).toHaveBeenLastCalledWith({ type: "clipboard_text", text: "same text" } satisfies InputMessage);
  });

  it("does not send an empty clipboard", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("") });
    const bridge = new ClipboardBridge(deps);

    await bridge.syncBeforePaste();

    expect(deps.send).not.toHaveBeenCalled();
  });

  it("does not send text over the limit, and shows a note", async () => {
    const big = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue(big) });
    const bridge = new ClipboardBridge(deps);
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});

    await bridge.syncBeforePaste();

    expect(deps.send).not.toHaveBeenCalled();
    expect(deps.notify).toHaveBeenCalledWith(expect.stringContaining("слишком большой"));
    warnSpy.mockRestore();
  });

  it("resolves without sending when readText rejects", async () => {
    const deps = makeDeps({ readText: vi.fn().mockRejectedValue(new Error("denied")) });
    const bridge = new ClipboardBridge(deps);

    await expect(bridge.syncBeforePaste()).resolves.toBeUndefined();
    expect(deps.send).not.toHaveBeenCalled();
  });

  it("resolves after a 10s timeout when readText never settles", async () => {
    vi.useFakeTimers();
    try {
      const readText = vi.fn().mockReturnValue(new Promise<string>(() => {}));
      const deps = makeDeps({ readText });
      const bridge = new ClipboardBridge(deps);

      const assertion = expect(bridge.syncBeforePaste()).resolves.toBeUndefined();
      await vi.advanceTimersByTimeAsync(10_000);
      await assertion;
      expect(deps.send).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("ClipboardBridge.syncFromClient", () => {
  it("syncFromClient sends new text and notes it", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("hello") });
    const bridge = new ClipboardBridge(deps);

    await bridge.syncFromClient();
    expect(deps.send).toHaveBeenCalledWith({ type: "clipboard_text", text: "hello" });
    expect(deps.notify).toHaveBeenCalledWith("Буфер телефона отправлен на хост");

    await bridge.syncFromClient();
    expect(deps.send).toHaveBeenCalledTimes(1);
  });

  it("syncFromClient is silent when the read is refused or empty", async () => {
    const refused = makeDeps({ readText: vi.fn().mockRejectedValue(new Error("denied")) });
    await expect(new ClipboardBridge(refused).syncFromClient()).resolves.toBeUndefined();
    expect(refused.send).not.toHaveBeenCalled();
    expect(refused.notify).not.toHaveBeenCalled();

    const empty = makeDeps({ readText: vi.fn().mockResolvedValue("") });
    await new ClipboardBridge(empty).syncFromClient();
    expect(empty.send).not.toHaveBeenCalled();
    expect(empty.notify).not.toHaveBeenCalled();
  });
});

describe("ClipboardBridge.onLocalClipboardChange", () => {
  it("sends new clipboard text, same checks as syncBeforePaste", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("changed") });
    const bridge = new ClipboardBridge(deps);

    await bridge.onLocalClipboardChange();

    expect(deps.send).toHaveBeenCalledWith({ type: "clipboard_text", text: "changed" } satisfies InputMessage);
  });

  it("does not send when it matches lastText", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("unchanged") });
    const bridge = new ClipboardBridge(deps);

    deps.send.mockClear();
    // Prime lastText via a first successful send.
    await bridge.onLocalClipboardChange();
    expect(deps.send).toHaveBeenCalledTimes(1);

    await bridge.onLocalClipboardChange();
    expect(deps.send).toHaveBeenCalledTimes(1);
  });

  it("sends the same text again after forgetLastText (files copied on the host)", async () => {
    const deps = makeDeps({ readText: vi.fn().mockResolvedValue("123") });
    const bridge = new ClipboardBridge(deps);

    await bridge.onLocalClipboardChange();
    bridge.forgetLastText();
    await bridge.onLocalClipboardChange();

    expect(deps.send).toHaveBeenCalledTimes(2);
  });

  it("resolves without throwing when readText rejects", async () => {
    const deps = makeDeps({ readText: vi.fn().mockRejectedValue(new Error("denied")) });
    const bridge = new ClipboardBridge(deps);

    await expect(bridge.onLocalClipboardChange()).resolves.toBeUndefined();
  });
});

describe("clipboard sync setting (slice E4)", () => {
  it("is off by default and when storage throws", () => {
    expect(loadClipboardSyncSetting({ getItem: () => null })).toBe(false);
    expect(
      loadClipboardSyncSetting({
        getItem: () => {
          throw new Error("denied");
        },
      }),
    ).toBe(false);
  });

  it("is on only for \"1\"", () => {
    expect(loadClipboardSyncSetting({ getItem: () => "1" })).toBe(true);
    expect(loadClipboardSyncSetting({ getItem: () => "0" })).toBe(false);
    expect(loadClipboardSyncSetting({ getItem: () => "true" })).toBe(false);
  });

  it("saves under the storage key and ignores a throwing storage", () => {
    const calls: Array<[string, string]> = [];
    saveClipboardSyncSetting({ setItem: (k, v) => calls.push([k, v]) }, true);
    saveClipboardSyncSetting({ setItem: (k, v) => calls.push([k, v]) }, false);
    expect(calls).toEqual([
      [CLIPBOARD_SYNC_STORAGE_KEY, "1"],
      [CLIPBOARD_SYNC_STORAGE_KEY, "0"],
    ]);
    expect(CLIPBOARD_SYNC_STORAGE_KEY).toBe("rcdesk.clipboardSync");
    expect(() =>
      saveClipboardSyncSetting(
        {
          setItem: () => {
            throw new Error("denied");
          },
        },
        true,
      ),
    ).not.toThrow();
  });
});


describe("ClipboardBridge images", () => {
  it("sends a local PNG in bounded ordered chunks and deduplicates it", async () => {
    const bytes = new Uint8Array(100_000).map((_, i) => i % 251);
    const image = new Blob([bytes.buffer as ArrayBuffer], { type: "image/png" });
    const deps = makeDeps({ readImage: vi.fn().mockResolvedValue(image) });
    const bridge = new ClipboardBridge(deps);

    await bridge.onLocalClipboardChange();

    const messages = deps.send.mock.calls.map(([msg]) => msg);
    expect(messages[0]).toEqual({ type: "clipboard_image_start", id: 1, size: bytes.length });
    expect(messages.at(-1)).toEqual({ type: "clipboard_image_end", id: 1 });
    const chunks = messages.slice(1, -1);
    expect(chunks).toHaveLength(196);
    expect(chunks.every((msg) => msg.type === "clipboard_image_chunk" && msg.data.length <= 65_536)).toBe(true);
    const decodedChunks = chunks.map((msg) => base64ToBytes(msg.type === "clipboard_image_chunk" ? msg.data : ""));
    const decoded = new Uint8Array(decodedChunks.reduce((sum, chunk) => sum + chunk.length, 0));
    let offset = 0;
    for (const chunk of decodedChunks) {
      decoded.set(chunk, offset);
      offset += chunk.length;
    }
    expect(decoded).toEqual(bytes);

    await bridge.onLocalClipboardChange();
    expect(deps.send).toHaveBeenCalledTimes(messages.length);
  });

  it("reassembles a host PNG and writes it as image/png", async () => {
    const writeImage = vi.fn().mockResolvedValue(undefined);
    const deps = makeDeps({ writeImage });
    const bridge = new ClipboardBridge(deps);
    const bytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 1, 2, 3]);

    bridge.onHostImageStart(4, bytes.length);
    bridge.onHostImageChunk(4, bytesToBase64(bytes.subarray(0, 3)));
    bridge.onHostImageChunk(4, bytesToBase64(bytes.subarray(3)));
    bridge.onHostImageEnd(4);
    await vi.waitFor(() => expect(writeImage).toHaveBeenCalledTimes(1));

    const blob = writeImage.mock.calls[0]![0];
    expect(blob.type).toBe("image/png");
    expect(new Uint8Array(await blob.arrayBuffer())).toEqual(bytes);
  });

  it("drops a host image with a wrong final size", async () => {
    const writeImage = vi.fn().mockResolvedValue(undefined);
    const bridge = new ClipboardBridge(makeDeps({ writeImage }));
    bridge.onHostImageStart(2, 100);
    bridge.onHostImageChunk(2, bytesToBase64(new Uint8Array([1, 2, 3])));
    bridge.onHostImageEnd(2);
    await flushMicrotasks();
    expect(writeImage).not.toHaveBeenCalled();
  });

  it("retries a refused host image on the next gesture", async () => {
    const writeImage = vi.fn().mockRejectedValueOnce(new Error("no focus")).mockResolvedValue(undefined);
    const deps = makeDeps({ writeImage });
    const bridge = new ClipboardBridge(deps);
    bridge.onHostImageStart(1, 1);
    bridge.onHostImageChunk(1, "eA==");
    bridge.onHostImageEnd(1);
    await flushMicrotasks();
    bridge.onFocusOrGesture();
    await vi.waitFor(() => expect(writeImage).toHaveBeenCalledTimes(2));
    expect(deps.notify).toHaveBeenCalledWith("Буфер обновлён с хоста");
  });

  it("does not echo a written host image back through clipboardchange", async () => {
    const writeImage = vi.fn().mockResolvedValue(undefined);
    const readImage = vi.fn().mockResolvedValue(new Blob([new Uint8Array([1, 2, 3])], { type: "image/png" }));
    const deps = makeDeps({ writeImage, readImage });
    const bridge = new ClipboardBridge(deps);
    bridge.onHostImageStart(1, 3);
    bridge.onHostImageChunk(1, bytesToBase64(new Uint8Array([1, 2, 3])));
    bridge.onHostImageEnd(1);
    await vi.waitFor(() => expect(writeImage).toHaveBeenCalled());

    await bridge.onLocalClipboardChange();
    expect(deps.send).not.toHaveBeenCalled();
  });
});
