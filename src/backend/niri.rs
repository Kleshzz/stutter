use std::{collections::HashMap, path::PathBuf};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use tracing::debug;

use super::{FocusChange, FocusEvent, WmBackend};
use crate::error::{Result, StutterError};

pub struct NiriBackend {
    reader: BufReader<UnixStream>,
    line: String,
    windows: HashMap<u64, NiriWindow>,
}

impl NiriBackend {
    pub async fn connect() -> Result<Self> {
        let path = niri_socket_path()?;
        let mut stream = UnixStream::connect(&path).await?;
        stream.write_all(b"{\"EventStream\":null}\n").await?;

        let mut reader = BufReader::new(stream);
        // consume the handshake response
        let mut handshake = String::new();
        reader.read_line(&mut handshake).await?;
        debug!("niri handshake: {}", handshake.trim());

        Ok(Self {
            reader,
            line: String::new(),
            windows: HashMap::new(),
        })
    }
}

fn niri_socket_path() -> Result<PathBuf> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").map_err(|_| StutterError::NoRuntimeDir)?;
    if let Ok(p) = std::env::var("NIRI_SOCKET") {
        return Ok(PathBuf::from(p));
    }
    Ok(PathBuf::from(runtime_dir).join("niri").join("socket"))
}

#[derive(serde::Deserialize)]
struct NiriEvent {
    #[serde(rename = "WindowFocusChanged")]
    window_focus_changed: Option<WindowFocusChanged>,
    #[serde(rename = "WindowsChanged")]
    windows_changed: Option<WindowsChanged>,
    #[serde(rename = "WindowOpenedOrChanged")]
    window_opened_or_changed: Option<WindowOpenedOrChanged>,
    #[serde(rename = "WindowClosed")]
    window_closed: Option<WindowClosed>,
}

#[derive(serde::Deserialize)]
struct WindowFocusChanged {
    id: Option<u64>,
    window: Option<NiriWindow>,
}

#[derive(serde::Deserialize)]
struct WindowsChanged {
    windows: Vec<NiriWindow>,
}

#[derive(serde::Deserialize)]
struct WindowOpenedOrChanged {
    window: NiriWindow,
}

#[derive(serde::Deserialize)]
struct WindowClosed {
    id: u64,
}

#[derive(serde::Deserialize)]
struct NiriWindow {
    id: u64,
    pid: Option<u32>,
    app_id: Option<String>,
    #[serde(default)]
    is_focused: bool,
}

fn focus_change_from_window(window: Option<&NiriWindow>) -> FocusChange {
    let Some(window) = window else {
        return FocusChange::Unfocused;
    };

    let Some(pid) = window.pid else {
        debug!("niri window {} has no pid; skipping priority boost", window.id);
        return FocusChange::FocusedWithoutPid;
    };

    FocusChange::Focused(FocusEvent {
        pid,
        addr: window.id.to_string(),
        class: window.app_id.clone(),
    })
}

fn handle_event(event: NiriEvent, windows: &mut HashMap<u64, NiriWindow>) -> Option<FocusChange> {
    if let Some(windows_changed) = event.windows_changed {
        windows.clear();
        windows.extend(
            windows_changed
                .windows
                .into_iter()
                .map(|window| (window.id, window)),
        );
    }

    if let Some(window_opened_or_changed) = event.window_opened_or_changed {
        let window = window_opened_or_changed.window;
        let id = window.id;
        let is_focused = window.is_focused;
        windows.insert(id, window);
        if is_focused {
            return Some(focus_change_from_window(windows.get(&id)));
        }
    }

    if let Some(window_closed) = event.window_closed {
        windows.remove(&window_closed.id);
    }

    let focus_change = event.window_focus_changed?;
    if let Some(window) = focus_change.window {
        return Some(focus_change_from_window(Some(&window)));
    }

    if let Some(id) = focus_change.id {
        return windows.get(&id).map(Some).map(focus_change_from_window);
    }

    Some(FocusChange::Unfocused)
}

impl WmBackend for NiriBackend {
    async fn next_focus_event(&mut self) -> Result<Option<FocusChange>> {
        loop {
            self.line.clear();
            let n = self.reader.read_line(&mut self.line).await?;
            if n == 0 {
                return Ok(None);
            }
            let event = match serde_json::from_str::<NiriEvent>(self.line.trim_end()) {
                Ok(e) => e,
                Err(e) => {
                    debug!("failed to parse niri event: {e} (line: {})", self.line.trim_end());
                    continue;
                }
            };
            if let Some(focus_change) = handle_event(event, &mut self.windows) {
                return Ok(Some(focus_change));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn parse_event(json: &str, windows: &mut HashMap<u64, NiriWindow>) -> Option<FocusChange> {
        let Ok(event) = serde_json::from_str::<NiriEvent>(json) else {
            return None;
        };
        handle_event(event, windows)
    }

    #[test]
    fn parses_window_focus_changed() {
        let json = r#"{"WindowFocusChanged":{"window":{"id":42,"pid":1234,"title":"foo","app_id":"bar"}}}"#;
        let event = parse_event(json, &mut HashMap::new()).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.pid, 1234);
        assert_eq!(event.addr, "42");
    }

    #[test]
    fn legacy_focus_event_does_not_populate_window_cache() {
        let mut windows = HashMap::new();
        let legacy_event = r#"{"WindowFocusChanged":{"window":{"id":42,"pid":1234,"app_id":"bar"}}}"#;
        assert!(matches!(
            parse_event(legacy_event, &mut windows),
            Some(FocusChange::Focused(_))
        ));
        assert!(parse_event(r#"{"WindowFocusChanged":{"id":42}}"#, &mut windows).is_none());
    }

    #[test]
    fn focus_lost_returns_unfocused() {
        // window = null means focus lost (empty workspace)
        let json = r#"{"WindowFocusChanged":{"window":null}}"#;
        let event = parse_event(json, &mut HashMap::new()).unwrap();
        assert!(matches!(event, FocusChange::Unfocused));
    }

    #[test]
    fn parses_current_focus_changed_by_id() {
        let mut windows = HashMap::new();
        let windows_changed = r#"{"WindowsChanged":{"windows":[{"id":42,"pid":1234,"app_id":"bar"}]}}"#;
        assert!(parse_event(windows_changed, &mut windows).is_none());

        let event = parse_event(r#"{"WindowFocusChanged":{"id":42}}"#, &mut windows).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.pid, 1234);
        assert_eq!(event.addr, "42");
        assert_eq!(event.class, Some("bar".to_string()));
    }

    #[test]
    fn updates_cache_for_opened_or_changed_window() {
        let mut windows = HashMap::new();
        let window_changed =
            r#"{"WindowOpenedOrChanged":{"window":{"id":42,"pid":1234,"app_id":"bar","is_focused":false}}}"#;
        assert!(parse_event(window_changed, &mut windows).is_none());

        let event = parse_event(r#"{"WindowFocusChanged":{"id":42}}"#, &mut windows).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.pid, 1234);
        assert_eq!(event.addr, "42");
    }

    #[test]
    fn focused_opened_window_emits_focus_change() {
        let mut windows = HashMap::new();
        let window_changed =
            r#"{"WindowOpenedOrChanged":{"window":{"id":42,"pid":1234,"app_id":"bar","is_focused":true}}}"#;
        let event = parse_event(window_changed, &mut windows).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.pid, 1234);
        assert_eq!(event.addr, "42");
    }

    #[test]
    fn removes_closed_window_from_cache() {
        let mut windows = HashMap::new();
        let windows_changed = r#"{"WindowsChanged":{"windows":[{"id":42,"pid":1234,"app_id":"bar"}]}}"#;
        assert!(parse_event(windows_changed, &mut windows).is_none());
        assert!(parse_event(r#"{"WindowClosed":{"id":42}}"#, &mut windows).is_none());
        assert!(parse_event(r#"{"WindowFocusChanged":{"id":42}}"#, &mut windows).is_none());
    }

    #[test]
    fn unknown_current_focus_id_is_ignored() {
        assert!(parse_event(r#"{"WindowFocusChanged":{"id":42}}"#, &mut HashMap::new()).is_none());
    }

    #[test]
    fn unrelated_event_returns_none() {
        let json = r#"{"WorkspaceActivated":{"id":1,"focused":true}}"#;
        assert!(parse_event(json, &mut HashMap::new()).is_none());
    }

    #[test]
    fn malformed_json_returns_none() {
        assert!(parse_event("not json", &mut HashMap::new()).is_none());
        assert!(parse_event("{}", &mut HashMap::new()).is_none());
    }

    #[test]
    fn window_without_pid_reports_focused_without_pid() {
        let json = r#"{"WindowFocusChanged":{"window":{"id":42}}}"#;
        let event = parse_event(json, &mut HashMap::new()).unwrap();
        assert!(matches!(event, FocusChange::FocusedWithoutPid));
    }

    #[test]
    fn parses_app_id_as_class() {
        let json = r#"{"WindowFocusChanged":{"window":{"id":1,"pid":99,"app_id":"firefox"}}}"#;
        let event = parse_event(json, &mut HashMap::new()).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.class, Some("firefox".to_string()));
    }

    #[test]
    fn missing_app_id_gives_empty_class() {
        let json = r#"{"WindowFocusChanged":{"window":{"id":1,"pid":99}}}"#;
        let event = parse_event(json, &mut HashMap::new()).unwrap();
        let FocusChange::Focused(event) = event else {
            panic!("expected Focused")
        };
        assert_eq!(event.class, None);
    }

    #[test]
    fn parses_multiple_events_independently() {
        let event1 = r#"{"WindowFocusChanged":{"window":{"id":1,"pid":11}}}"#;
        let event2 = r#"{"WindowFocusChanged":{"window":{"id":2,"pid":22}}}"#;

        let mut windows = HashMap::new();
        let parsed1 = parse_event(event1, &mut windows).unwrap();
        let parsed2 = parse_event(event2, &mut windows).unwrap();

        let FocusChange::Focused(e1) = parsed1 else {
            panic!("expected Focused")
        };
        let FocusChange::Focused(e2) = parsed2 else {
            panic!("expected Focused")
        };

        assert_eq!(e1.pid, 11);
        assert_eq!(e2.pid, 22);
    }
}
