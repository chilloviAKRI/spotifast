//! Follows Omarchy's corners and takes Hyprland's border off skinned windows.
//!
//! A skin paints every pixel of its window, and on Hyprland a window with no
//! decorations still gets the compositor's border, rounded corners and
//! shadow: a rectangle around a skin that is not one. Wayland has no way to
//! ask for less, so this asks Hyprland over its own socket.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

/// A window takes a moment to reach the compositor's list.
const ATTEMPTS: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_millis(1500),
];

/// Moves on whenever the windows wanted change, stopping older attempts: the
/// main window, which shares this process, keeps its border.
static WANTED: AtomicU64 = AtomicU64::new(0);

fn socket() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let instance = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    Some(
        PathBuf::from(runtime)
            .join("hypr")
            .join(instance)
            .join(".socket.sock"),
    )
}

fn request(socket: &PathBuf, text: &str) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(text.as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// One listener survives window recreation and switching to the mini player.
#[derive(Clone)]
pub(crate) struct DesktopCorners(Arc<AtomicU8>);

const UNSET: u8 = u8::MAX;

impl DesktopCorners {
    pub(crate) fn watch(wake: impl Fn() + Send + 'static) -> Option<Self> {
        let socket = socket()?;
        let home = PathBuf::from(std::env::var_os("HOME")?);
        if !home.join(".local/state/omarchy/current").is_dir() {
            return None;
        }
        let radius = Arc::new(AtomicU8::new(UNSET));
        let shared = radius.clone();
        std::thread::Builder::new()
            .name("spotifast-corners".into())
            .spawn(move || {
                // Subscribe first so a reload during the initial read is not lost.
                let events = UnixStream::connect(socket.with_file_name(".socket2.sock"));
                let refresh = || {
                    if let Ok(reply) = request(&socket, "j/getoption decoration:rounding")
                        && let Some(value) = rounding(&reply)
                        && shared.swap(value, Ordering::Relaxed) != value
                    {
                        log::debug!("Omarchy corner radius: {value}");
                        wake();
                    }
                };
                refresh();
                if let Ok(events) = events {
                    for line in BufReader::new(events).lines().map_while(Result::ok) {
                        if line.starts_with("configreloaded>>") {
                            refresh();
                        }
                    }
                }
            })
            .ok()?;
        Some(Self(radius))
    }
}

fn rounding(reply: &str) -> Option<u8> {
    let option: serde_json::Value = serde_json::from_str(reply).ok()?;
    Some(option["int"].as_u64()?.min(UNSET as u64 - 1) as u8)
}

impl egui::Plugin for DesktopCorners {
    fn debug_name(&self) -> &'static str {
        "Omarchy corners"
    }

    // Both fastframe and Spotifast paint their own rounded rectangles.
    // Adjust them together before tessellation, including textured covers.
    fn output_hook(&mut self, _: &egui::Context, output: &mut egui::FullOutput) {
        let radius = self.0.load(Ordering::Relaxed);
        if radius != UNSET {
            for clipped in &mut output.shapes {
                apply_corners(&mut clipped.shape, radius);
            }
        }
    }
}

fn apply_corners(shape: &mut egui::Shape, radius: u8) {
    match shape {
        egui::Shape::Vec(children) => {
            for child in children {
                apply_corners(child, radius);
            }
        }
        egui::Shape::Rect(rect) => {
            let corners = &mut rect.corner_radius;
            let edge = rect.rect.width().min(rect.rect.height());
            // Preserve small glyphs, slider tracks and circular portraits.
            if edge < 12.0
                || ((rect.rect.width() - rect.rect.height()).abs() < 1.0
                    && f32::from(corners.nw) * 2.0 >= edge - 1.0
                    && corners.is_same())
            {
                return;
            }
            let value = radius.min((edge * 0.5) as u8);
            for corner in [
                &mut corners.nw,
                &mut corners.ne,
                &mut corners.sw,
                &mut corners.se,
            ] {
                if *corner != 0 {
                    *corner = value;
                }
            }
        }
        _ => {}
    }
}

/// This process's windows in Hyprland's list of clients.
fn addresses(clients: &str, pid: u32) -> Vec<String> {
    let Ok(serde_json::Value::Array(clients)) = serde_json::from_str(clients) else {
        return Vec::new();
    };
    clients
        .iter()
        .filter(|client| client["pid"].as_u64() == Some(u64::from(pid)))
        .filter_map(|client| client["address"].as_str())
        .filter(|address| address.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .map(str::to_owned)
        .collect()
}

fn bare(address: &str) -> String {
    let set = |prop: &str, value: &str| {
        format!(
            "hl.dispatch(hl.dsp.window.set_prop({{ prop = \"{prop}\", value = \"{value}\", \
             window = \"address:{address}\" }}))"
        )
    };
    format!(
        "/eval {} {} {} {}",
        set("border_size", "0"),
        set("rounding", "0"),
        set("no_shadow", "1"),
        // Blur shows through the see-through window around a shaped skin.
        set("no_blur", "1"),
    )
}

/// Takes the border off this process's windows, off the window's thread.
pub fn bare_skin_windows() {
    if cfg!(test) {
        return;
    }
    let Some(socket) = socket() else {
        return;
    };
    let wanted = WANTED.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        for wait in ATTEMPTS {
            std::thread::sleep(wait);
            if WANTED.load(Ordering::Relaxed) != wanted {
                return;
            }
            let clients = match request(&socket, "j/clients") {
                Ok(clients) => clients,
                Err(error) => {
                    log::debug!("could not list Hyprland's windows: {error}");
                    return;
                }
            };
            for address in addresses(&clients, std::process::id()) {
                if let Err(error) = request(&socket, &bare(&address)) {
                    log::debug!("could not take the border off a skin: {error}");
                }
            }
        }
    });
}

/// Stops any attempt under way: the next window is the main one.
pub fn keep_borders() {
    WANTED.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharp_corners_are_distinct_from_an_unavailable_option() {
        assert_eq!(rounding(r#"{"int":0,"set":true}"#), Some(0));
        assert_eq!(rounding(r#"{"int":6}"#), Some(6));
        assert_eq!(rounding(r#"{"int":-1}"#), None);
        assert_eq!(rounding("unknown option"), None);
    }

    #[test]
    fn panels_follow_corners_but_portraits_tracks_and_square_edges_do_not() {
        use egui::{Color32, CornerRadius, Pos2, Rect, Shape, vec2};
        let painted = |width, height, original, radius| {
            let rect = Rect::from_min_size(Pos2::ZERO, vec2(width, height));
            let mut shape = Shape::rect_filled(rect, original, Color32::WHITE);
            apply_corners(&mut shape, radius);
            let Shape::Rect(rect) = shape else {
                unreachable!()
            };
            rect.corner_radius
        };
        let same = CornerRadius::same;
        assert_eq!(painted(120., 30., same(8), 0), same(0));
        assert_eq!(painted(120., 30., same(8), 6), same(6));
        assert_eq!(painted(40., 40., same(20), 0), same(20));
        assert_eq!(painted(100., 4., same(2), 0), same(2));
        let joined = CornerRadius { nw: 0, ..same(8) };
        assert_eq!(
            painted(80., 30., joined, 6),
            CornerRadius { nw: 0, ..same(6) }
        );
    }

    #[test]
    fn only_this_process_windows_are_touched() {
        let clients = r#"[
            {"address": "0xa1", "pid": 7},
            {"address": "0xb2", "pid": 8},
            {"address": "0xc3\" }))", "pid": 7}
        ]"#;
        assert_eq!(addresses(clients, 7), ["0xa1"]);
        assert!(addresses("not json", 7).is_empty());
    }

    #[test]
    fn the_request_names_the_window_each_time() {
        let text = bare("0xa1");
        assert!(text.starts_with("/eval "));
        assert_eq!(text.matches("window = \"address:0xa1\"").count(), 4);
        assert!(text.contains("prop = \"no_blur\", value = \"1\""));
    }
}
