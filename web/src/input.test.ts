import { describe, expect, it, vi } from "vitest";
import { attachInput, KeyMessageGate, keyToMessage, mapPointer, normalizeWheel, unmapPointer } from "./input";
import { keyRemapMode } from "./keyRemap";
import type { InputMessage } from "./generated/InputMessage";

describe("mapPointer", () => {
  // A 16:9 frame (1600x900) inside a 4:3 element (800x600): the frame fills
  // the element's width and is letterboxed top/bottom (height 450 instead
  // of 600, centered -> a 75px bar above and below).
  const rect = { left: 0, top: 0, width: 800, height: 600 };
  const videoWidth = 1600;
  const videoHeight = 900;

  it("maps the center of the element to the center of the frame", () => {
    expect(mapPointer(400, 300, rect, videoWidth, videoHeight)).toEqual({ x: 0.5, y: 0.5 });
  });

  it("returns null for a point inside the letterbox bar", () => {
    expect(mapPointer(400, 10, rect, videoWidth, videoHeight)).toBeNull();
  });

  it("maps the top-left corner of the frame to (0,0)", () => {
    expect(mapPointer(0, 75, rect, videoWidth, videoHeight)).toEqual({ x: 0, y: 0 });
  });

  it("returns null when the video has no intrinsic size yet", () => {
    expect(mapPointer(400, 300, rect, 0, 0)).toBeNull();
  });
});

describe("unmapPointer", () => {
  const rect = { left: 10, top: 20, width: 800, height: 600 };

  it("is the inverse of mapPointer (letterboxed top/bottom)", () => {
    for (const [cx, cy] of [
      [410, 320],
      [10, 95],
      [500, 400],
    ] as const) {
      const p = mapPointer(cx, cy, rect, 1600, 900);
      expect(p).not.toBeNull();
      const back = unmapPointer(p!.x, p!.y, rect, 1600, 900);
      expect(back!.clientX).toBeCloseTo(cx);
      expect(back!.clientY).toBeCloseTo(cy);
    }
  });

  it("is the inverse of mapPointer (letterboxed left/right)", () => {
    const p = mapPointer(300, 200, rect, 900, 1600);
    const back = unmapPointer(p!.x, p!.y, rect, 900, 1600);
    expect(back!.clientX).toBeCloseTo(300);
    expect(back!.clientY).toBeCloseTo(200);
  });

  it("returns null for a degenerate video size", () => {
    expect(unmapPointer(0.5, 0.5, rect, 0, 0)).toBeNull();
  });
});

describe("normalizeWheel", () => {
  it("converts pixel-mode deltas to lines, rounded to 0.1", () => {
    expect(normalizeWheel(0, 53, 0)).toEqual({ dx: 0, dy: 1.3 });
  });

  it("passes line-mode deltas through unchanged", () => {
    expect(normalizeWheel(0, 3, 1)).toEqual({ dx: 0, dy: 3 });
  });

  it("multiplies page-mode deltas by 3", () => {
    expect(normalizeWheel(0, 2, 2)).toEqual({ dx: 0, dy: 6 });
  });
});

describe("keyToMessage", () => {
  it("forwards an auto-repeat keydown of an ordinary key as pressed", () => {
    for (const code of ["ArrowLeft", "Backspace"]) {
      expect(keyToMessage(code, true, true)).toEqual({ type: "key", code, pressed: true });
    }
  });

  it("returns null for an auto-repeat keydown of a modifier", () => {
    for (const code of ["ShiftLeft", "MetaLeft", "ControlRight", "AltLeft", "OSRight", "CapsLock"]) {
      expect(keyToMessage(code, true, true)).toBeNull();
    }
  });

  it("applies the remap to a repeated ordinary key like the first keydown", () => {
    expect(keyToMessage("ArrowLeft", true, true, "cmd-as-ctrl")).toEqual(
      keyToMessage("ArrowLeft", true, false, "cmd-as-ctrl"),
    );
    expect(keyToMessage("MetaLeft", true, true, "cmd-as-ctrl")).toBeNull();
  });

  it("builds a Key message for a non-repeat event", () => {
    expect(keyToMessage("KeyA", true, false)).toEqual({
      type: "key",
      code: "KeyA",
      pressed: true,
    });
  });

  it("builds a Key message for a key-up event", () => {
    expect(keyToMessage("ShiftLeft", false, false)).toEqual({
      type: "key",
      code: "ShiftLeft",
      pressed: false,
    });
  });

  // Slice 3.5f: `cmdAsCtrl` remaps Meta codes for both keydown and keyup,
  // the same way (`code: remapCode(code, cmdAsCtrl)`) -- see `keyRemap.ts`'s
  // own tests for the remap rule itself.
  it("remaps MetaLeft to ControlLeft on keydown in cmd-as-ctrl mode", () => {
    expect(keyToMessage("MetaLeft", true, false, "cmd-as-ctrl")).toEqual({
      type: "key",
      code: "ControlLeft",
      pressed: true,
    });
  });

  it("remaps MetaRight to ControlRight on keyup in cmd-as-ctrl mode", () => {
    expect(keyToMessage("MetaRight", false, false, "cmd-as-ctrl")).toEqual({
      type: "key",
      code: "ControlRight",
      pressed: false,
    });
  });

  it("ctrl-as-cmd swaps Control/Meta symmetrically on keydown and keyup", () => {
    expect(keyToMessage("ControlLeft", true, false, "ctrl-as-cmd")).toEqual({
      type: "key",
      code: "MetaLeft",
      pressed: true,
    });
    expect(keyToMessage("ControlLeft", false, false, "ctrl-as-cmd")).toEqual({
      type: "key",
      code: "MetaLeft",
      pressed: false,
    });
    expect(keyToMessage("MetaRight", true, false, "ctrl-as-cmd")).toEqual({
      type: "key",
      code: "ControlRight",
      pressed: true,
    });
    expect(keyToMessage("MetaRight", false, false, "ctrl-as-cmd")).toEqual({
      type: "key",
      code: "ControlRight",
      pressed: false,
    });
  });

  it("sends Cmd+V from a Mac as a balanced Ctrl+V sequence on Linux", () => {
    const mode = keyRemapMode(true, "linux", true);
    expect([
      keyToMessage("MetaLeft", true, false, mode),
      keyToMessage("KeyV", true, false, mode),
      keyToMessage("KeyV", false, false, mode),
      keyToMessage("MetaLeft", false, false, mode),
    ]).toEqual([
      { type: "key", code: "ControlLeft", pressed: true },
      { type: "key", code: "KeyV", pressed: true },
      { type: "key", code: "KeyV", pressed: false },
      { type: "key", code: "ControlLeft", pressed: false },
    ]);
  });

  it("leaves Meta codes alone in none mode or when omitted", () => {
    expect(keyToMessage("MetaLeft", true, false, "none")).toEqual({
      type: "key",
      code: "MetaLeft",
      pressed: true,
    });
    expect(keyToMessage("MetaLeft", true, false)).toEqual({
      type: "key",
      code: "MetaLeft",
      pressed: true,
    });
  });
});

describe("attachInput paste", () => {
  it("sends one balanced paste click and ignores Safari auto-repeat", async () => {
    const windowTarget = new EventTarget();
    const documentTarget = Object.assign(new EventTarget(), { hidden: false });
    vi.stubGlobal("window", windowTarget);
    vi.stubGlobal("document", documentTarget);
    try {
      const video = Object.assign(new EventTarget(), {
        getBoundingClientRect: () => ({ left: 0, top: 0, width: 100, height: 100 }),
        videoWidth: 100,
        videoHeight: 100,
      }) as unknown as HTMLVideoElement;
      const sent: InputMessage[] = [];
      const input = {
        readyState: "open",
        send: vi.fn((data: string) => sent.push(JSON.parse(data) as InputMessage)),
      } as unknown as RTCDataChannel;
      const pointer = { readyState: "open", send: vi.fn() } as unknown as RTCDataChannel;
      const detach = attachInput(video, { input, pointer }, { beforePaste: () => Promise.resolve() }, () => "cmd-as-ctrl");
      const key = (type: string, code: string, metaKey: boolean, repeat = false): Event =>
        Object.assign(new Event(type, { cancelable: true }), { code, metaKey, ctrlKey: false, altKey: false, repeat });

      video.dispatchEvent(key("keydown", "MetaLeft", true));
      video.dispatchEvent(key("keydown", "KeyV", true));
      video.dispatchEvent(key("keydown", "KeyV", true, true));
      video.dispatchEvent(key("keyup", "KeyV", true));
      video.dispatchEvent(key("keyup", "MetaLeft", false));
      await Promise.resolve();
      await Promise.resolve();

      expect(sent).toEqual([
        { type: "key", code: "ControlLeft", pressed: true },
        { type: "key", code: "KeyV", pressed: true },
        { type: "key", code: "KeyV", pressed: false },
        { type: "release_all" },
        { type: "key", code: "KeyV", pressed: false },
        { type: "key", code: "ControlLeft", pressed: false },
      ]);
      detach();
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

describe("KeyMessageGate", () => {
  const key = (code: string): InputMessage => ({ type: "key", code, pressed: true });

  it("forwards messages straight to the sink while closed", () => {
    const gate = new KeyMessageGate();
    const sent: InputMessage[] = [];

    gate.send(key("KeyA"), (m) => sent.push(m));

    expect(sent).toEqual([key("KeyA")]);
  });

  it("queues messages while open and flushes them in order on release", () => {
    const gate = new KeyMessageGate();
    const sent: InputMessage[] = [];

    gate.open();
    gate.send(key("KeyV"), (m) => sent.push(m));
    gate.send(key("KeyB"), (m) => sent.push(m));
    gate.send({ type: "release_all" }, (m) => sent.push(m));
    expect(sent).toEqual([]); // nothing sent yet -- still queued

    gate.release((m) => sent.push(m));

    expect(sent).toEqual([key("KeyV"), key("KeyB"), { type: "release_all" }]);
  });

  it("sends immediately again after release closes the gate", () => {
    const gate = new KeyMessageGate();
    const sent: InputMessage[] = [];

    gate.open();
    gate.send(key("KeyV"), (m) => sent.push(m));
    gate.release((m) => sent.push(m));

    gate.send(key("KeyC"), (m) => sent.push(m));

    expect(sent).toEqual([key("KeyV"), key("KeyC")]);
  });

  it("still flushes the queue on release even after a rejected wait (caller's responsibility to call release)", async () => {
    const gate = new KeyMessageGate();
    const sent: InputMessage[] = [];

    gate.open();
    gate.send(key("KeyV"), (m) => sent.push(m));

    // Simulates `attachInput`'s `wait.catch(...).then(() => gate.release(...))`
    // -- release still runs, and in the same order, whether the awaited
    // promise resolved or rejected.
    await Promise.reject(new Error("boom"))
      .catch(() => {})
      .then(() => gate.release((m) => sent.push(m)));

    expect(sent).toEqual([key("KeyV")]);
  });
});
