//! Follow the same fontconfig face and shell base size as Omarchy.
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use fastframe_fonts::LocalFont;
use notify::{RecursiveMode, Watcher};

struct Typography {
    face: Option<LocalFont>,
    size: u16,
}

pub(crate) struct DesktopFont {
    updates: mpsc::Receiver<Typography>,
    current: Option<Typography>,
}

impl DesktopFont {
    pub(crate) fn watch(wake: impl Fn() + Send + 'static) -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let current = home.join(".local/state/omarchy/current");
        if !current.is_dir() {
            return None;
        }
        let (send, updates) = mpsc::channel();
        std::thread::Builder::new()
            .name("spotifast-font".into())
            .spawn(move || {
                let config = home.join(".config");
                let (changed, events) = mpsc::sync_channel(1);
                let mut watcher =
                    notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                        if let Ok(event) = event
                            && !event.kind.is_access()
                            && event.paths.iter().any(|path| {
                                matches!(
                                    path.file_name().and_then(|name| name.to_str()),
                                    Some("fonts.conf" | "shell.toml" | "theme" | "fontconfig")
                                )
                            })
                        {
                            let _ = changed.try_send(());
                        }
                    })
                    .ok();
                if let Some(watcher) = &mut watcher {
                    for dir in [
                        config.join("omarchy"),
                        config.join("fontconfig"),
                        config.clone(),
                    ] {
                        let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
                    }
                    // Omarchy replaces the entire theme directory.
                    let _ = watcher.watch(&current, RecursiveMode::Recursive);
                }
                let mut previous = None;
                let mut face = None;
                loop {
                    let size = base_size(&config.join("omarchy/shell.toml"))
                        .or_else(|| base_size(&current.join("theme/shell.toml")))
                        .unwrap_or(12);
                    let matched = match_font();
                    let key = (matched.clone(), size);
                    if previous.as_ref() != Some(&key) {
                        if let Some((path, index)) = &matched
                            && previous.as_ref().is_none_or(|(old, _)| old != &matched)
                            && let Ok(font) = LocalFont::load(path, *index)
                        {
                            face = Some(font);
                        }
                        log::info!("Omarchy font: {matched:?}, base size {size}px");
                        previous = Some(key);
                        if send
                            .send(Typography {
                                face: face.clone(),
                                size,
                            })
                            .is_err()
                        {
                            break;
                        }
                        wake();
                    }
                    if events.recv().is_err() {
                        break;
                    }
                    // Coalesce the truncate/write pair and atomic renames.
                    while events.recv_timeout(Duration::from_millis(100)).is_ok() {}
                    if let Some(watcher) = &mut watcher {
                        let _ =
                            watcher.watch(&config.join("fontconfig"), RecursiveMode::NonRecursive);
                    }
                }
            })
            .ok()?;
        Some(Self {
            updates,
            current: None,
        })
    }

    pub(crate) fn attach(&self, ctx: &egui::Context) {
        if let Some(font) = &self.current {
            crate::theme::install_fonts(ctx, font.face.clone());
        }
    }

    pub(crate) fn scale(&self) -> f32 {
        // Spotifast's Body and Button styles are both 14 points at 100%.
        self.current
            .as_ref()
            .map_or(1.0, |font| f32::from(font.size) / 14.0)
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context, zoom: f32) {
        if let Some(next) = self.updates.try_iter().last() {
            self.current = Some(next);
            self.attach(ctx);
            ctx.set_zoom_factor((zoom * self.scale()).clamp(0.2, 5.0));
            ctx.request_repaint();
        }
    }
}

fn match_font() -> Option<(PathBuf, u32)> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\\n%{index}", "monospace"])
        .output()
        .ok()?;
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let (path, index) = text.split_once('\n')?;
    // Fontconfig packs a variable font's named instance in the high bits.
    Some((path.into(), index.trim().parse::<u32>().ok()? & 0xffff))
}

fn base_size(path: &Path) -> Option<u16> {
    parse_size(&std::fs::read_to_string(path).ok()?)
}

fn parse_size(text: &str) -> Option<u16> {
    let mut font = false;
    for line in text.lines() {
        let line = line.split('#').next()?.trim();
        if line.starts_with('[') {
            font = line == "[font]";
        } else if font
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "base-size"
        {
            return value.trim().parse().ok().filter(|size| *size > 0);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_font_section_sets_the_base() {
        assert_eq!(
            parse_size("base-size=19\n[font] # test\n base-size = 14 # px"),
            Some(14)
        );
        assert_eq!(
            parse_size("[font]\n# base-size=16\n[bar]\nbase-size=18"),
            None
        );
        assert_eq!(parse_size("[font]\nbase-size=0"), None);
    }
}
