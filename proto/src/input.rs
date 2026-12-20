//! Messages sent by the web client over the `input` and `pointer` data
//! channels (see ARCHITECTURE.md §5 and §7) to drive the host's mouse and
//! keyboard.
//!
//! `PointerMove` travels on the unreliable/unordered `pointer` channel (a
//! stale position is worthless once a newer one exists); everything else
//! travels on the reliable, ordered `input` channel.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// A mouse button, named the way `enigo::Button` names them (see
/// `docs/host-libs-api-notes.md`), not by DOM `MouseEvent.button` index --
/// the client maps 0/1/2/3/4 to these before sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum PointerButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

/// A single input event from the client, JSON-encoded on the wire (see
/// ARCHITECTURE.md §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum InputMessage {
    /// channel `pointer`. `x`/`y` are normalized `[0,1]` relative to the
    /// captured screen (see ARCHITECTURE.md §7); the host scales them to its
    /// own pixel coordinates.
    PointerMove {
        x: f64,
        y: f64,
    },
    /// channel `input`. `x`/`y` carry the same normalized position as
    /// `PointerMove` so the host can place the cursor before clicking even
    /// if the last `pointer` message hasn't arrived yet (the two channels
    /// are independent and unordered relative to each other).
    PointerButton {
        button: PointerButton,
        pressed: bool,
        x: f64,
        y: f64,
    },
    /// channel `input`. `dx`/`dy` are in "lines" (a positive `dy` scrolls
    /// down); `x`/`y` are the normalized pointer position, same reasoning as
    /// `PointerButton`.
    Wheel {
        dx: f64,
        dy: f64,
        x: f64,
        y: f64,
    },
    /// channel `input`. `code` is the W3C `KeyboardEvent.code` value
    /// ("KeyA", "ShiftLeft", "ArrowUp", ...) -- the physical key, not the
    /// character it produces (see ARCHITECTURE.md §7).
    Key {
        code: String,
        pressed: bool,
    },
    /// channel `input`. The client lost input focus (window blur or the tab
    /// went hidden): release every key/button the host currently thinks is
    /// held, since no matching "up" event will ever arrive for them.
    ReleaseAll,
    /// channel `input`, deliberately *not* `pointer` or `control` (slice
    /// 2.5b): client -> host, the client's clipboard text changed. The host
    /// applies it to its own clipboard synchronously, in-line with the
    /// reliable, ordered `input` stream (not routed through the same queue
    /// as `Key`/`PointerButton`, but handled just as sequentially) -- so by
    /// the time the very next `Key` event (e.g. Cmd+V) arrives, the host's
    /// clipboard is guaranteed already updated. `text` over
    /// `host::clipboard::MAX_CLIPBOARD_BYTES` (200_000 UTF-8 bytes) is
    /// dropped on the host with a `warn` (length only, never content). See
    /// `proto::control::ControlMessage::ClipboardText` for the host ->
    /// client direction.
    ClipboardText {
        text: String,
    },
    /// channel `input`: start of a PNG clipboard image, followed by ordered
    /// base64 chunks and `ClipboardImageEnd` with the same id.
    ClipboardImageStart {
        id: u32,
        size: u32,
    },
    ClipboardImageChunk {
        id: u32,
        data: String,
    },
    ClipboardImageEnd {
        id: u32,
    },
    /// channel `input`. Printable characters the client cannot express as a
    /// physical key code (the phone's on-screen keyboard, slice H2; see
    /// ARCHITECTURE.md §7, where `Text { string }` was promised). Control
    /// keys (Enter, Backspace, Tab) still travel as `Key`. The host types the
    /// string as Unicode input, bypassing the keyboard layout. A `text` over
    /// `host::input::MAX_TEXT_BYTES` (4096 UTF-8 bytes) is dropped on the host
    /// with a `warn` (length only, never content).
    Text {
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_round_trips_through_json_with_exact_shape() {
        let key = InputMessage::Key {
            code: "KeyA".to_string(),
            pressed: true,
        };

        let json = serde_json::to_string(&key).expect("serialize");
        assert_eq!(json, r#"{"type":"key","code":"KeyA","pressed":true}"#);

        let round_tripped: InputMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, key);
    }

    #[test]
    fn pointer_button_round_trips_through_json_with_exact_shape() {
        let msg = InputMessage::PointerButton {
            button: PointerButton::Right,
            pressed: false,
            x: 0.25,
            y: 0.75,
        };

        let json = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(
            json,
            r#"{"type":"pointer_button","button":"right","pressed":false,"x":0.25,"y":0.75}"#
        );

        let round_tripped: InputMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, msg);
    }

    #[test]
    fn release_all_round_trips_through_json() {
        let msg = InputMessage::ReleaseAll;

        let json = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(json, r#"{"type":"release_all"}"#);

        let round_tripped: InputMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, msg);
    }

    #[test]
    fn text_round_trips_through_json_with_exact_shape() {
        let msg = InputMessage::Text {
            text: "привет".to_string(),
        };

        let json = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(json, r#"{"type":"text","text":"привет"}"#);

        let round_tripped: InputMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, msg);
    }

    #[test]
    fn clipboard_text_round_trips_through_json_with_exact_shape() {
        let msg = InputMessage::ClipboardText {
            text: "hello from client".to_string(),
        };

        let json = serde_json::to_string(&msg).expect("serialize");
        assert_eq!(
            json,
            r#"{"type":"clipboard_text","text":"hello from client"}"#
        );

        let round_tripped: InputMessage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_tripped, msg);
    }

    #[test]
    fn clipboard_image_messages_have_exact_shape() {
        let start = InputMessage::ClipboardImageStart {
            id: 9,
            size: 100_000,
        };
        assert_eq!(
            serde_json::to_string(&start).unwrap(),
            r#"{"type":"clipboard_image_start","id":9,"size":100000}"#
        );
        let chunk = InputMessage::ClipboardImageChunk {
            id: 9,
            data: "iVBORw==".into(),
        };
        assert_eq!(
            serde_json::to_string(&chunk).unwrap(),
            r#"{"type":"clipboard_image_chunk","id":9,"data":"iVBORw=="}"#
        );
        let end = InputMessage::ClipboardImageEnd { id: 9 };
        assert_eq!(
            serde_json::to_string(&end).unwrap(),
            r#"{"type":"clipboard_image_end","id":9}"#
        );
        for msg in [start, chunk, end] {
            let json = serde_json::to_string(&msg).unwrap();
            assert_eq!(serde_json::from_str::<InputMessage>(&json).unwrap(), msg);
        }
    }
}
