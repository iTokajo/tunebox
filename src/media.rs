//! OS media integration: hardware media keys and the system "Now Playing"
//! widget (macOS Control Center, Windows SMTC, Linux MPRIS).

use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};
use std::time::Duration;

pub struct Media {
    controls: Option<MediaControls>,
}

impl Media {
    /// `hwnd` is required on Windows (the app window's handle), ignored elsewhere.
    pub fn new(hwnd: Option<*mut std::ffi::c_void>, on_event: impl Fn(MediaControlEvent) + Send + 'static) -> Self {
        let config = PlatformConfig {
            dbus_name: "ytmusic_standalone",
            display_name: "YTMusic Standalone",
            hwnd,
        };
        let controls = match MediaControls::new(config) {
            Ok(mut c) => match c.attach(on_event) {
                Ok(()) => Some(c),
                Err(e) => {
                    eprintln!("media keys unavailable: {e:?}");
                    None
                }
            },
            Err(e) => {
                eprintln!("media keys unavailable: {e:?}");
                None
            }
        };
        Self { controls }
    }

    pub fn set_track(&mut self, title: &str, artist: &str, cover_url: &str, duration: Option<f64>) {
        if let Some(c) = self.controls.as_mut() {
            let _ = c.set_metadata(MediaMetadata {
                title: Some(title),
                artist: Some(artist),
                album: None,
                cover_url: (!cover_url.is_empty()).then_some(cover_url),
                duration: duration.filter(|d| *d > 0.0).map(Duration::from_secs_f64),
            });
        }
    }

    pub fn set_playing(&mut self, playing: bool, position: f64) {
        if let Some(c) = self.controls.as_mut() {
            let progress = Some(MediaPosition(Duration::from_secs_f64(position.max(0.0))));
            let _ = c.set_playback(if playing {
                MediaPlayback::Playing { progress }
            } else {
                MediaPlayback::Paused { progress }
            });
        }
    }

    pub fn set_stopped(&mut self) {
        if let Some(c) = self.controls.as_mut() {
            let _ = c.set_playback(MediaPlayback::Stopped);
        }
    }
}
