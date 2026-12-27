use std::path::PathBuf;
use std::time::{Duration, Instant};

use media_image::{DecodedImage, FolderIndex, LoadResult};
use viewer_core::command::CommandRegistry;
use viewer_core::config::{AppConfig, ScaleFilterMode};
use viewer_core::media::SessionId;

/// Headless viewer state. All methods in this module are pure with respect
/// to the GUI: they only change values and never perform file or network I/O.
#[derive(Debug)]
pub struct ViewerState {
    pub current_session: SessionId,
    pub current_image: Option<DecodedImage>,
    pub current_path: Option<PathBuf>,
    pub folder: FolderIndex,
    pub config: AppConfig,
    pub commands: CommandRegistry,
    pub zoom: f32,
    pub pan: [f32; 2],
    pub fit_to_window: bool,
    pub show_details_drawer: bool,
    pub show_settings_modal: bool,
    pub show_annotation_bar: bool,
    pub show_layer_panel: bool,
    /// Opt-in Anime Checker (X-Sheet) mode flag. Off by default for zero normal-mode overhead.
    pub checker_mode: bool,
    /// True while the video scrubber is being dragged: keeps the chrome
    /// visible even past the idle interval (Batch 7 Phase A).
    pub video_scrubbing: bool,
    pub is_fullscreen: bool,
    pub status_message: Option<String>,
    /// Expiry of the transient status toast (1.8 s after it was set).
    pub status_expires_at: Option<Instant>,
    pub last_pointer_activity: Instant,
}

impl ViewerState {
    pub fn new(config: AppConfig) -> Self {
        let commands = CommandRegistry::from_defaults_with_overrides(&config.shortcuts);
        Self {
            current_session: SessionId::default(),
            current_image: None,
            current_path: None,
            folder: FolderIndex::default(),
            config,
            commands,
            zoom: 1.0,
            pan: [0.0; 2],
            fit_to_window: true,
            show_details_drawer: false,
            show_settings_modal: false,
            show_annotation_bar: false,
            show_layer_panel: false,
            checker_mode: false,
            video_scrubbing: false,
            is_fullscreen: false,
            status_message: None,
            status_expires_at: None,
            last_pointer_activity: Instant::now(),
        }
    }

    /// Rebuilds the active shortcut table from `config.shortcuts`.
    pub fn rebuild_commands_from_config(&mut self) {
        self.commands = CommandRegistry::from_defaults_with_overrides(&self.config.shortcuts);
    }

    /// Marks a new visible load generation while keeping the previous image
    /// on screen until the replacement finishes decoding (prevents flicker).
    pub fn begin_load(&mut self, session_id: SessionId, path: PathBuf) {
        self.current_session = session_id;
        self.current_path = Some(path);
        self.status_message = Some("Loading image...".to_owned());
        self.status_expires_at = Some(Instant::now() + Duration::from_millis(1800));
    }

    /// Sets a transient status toast expiring 1.8 s after `now`.
    pub fn set_status_message(&mut self, message: String, now: Instant) {
        self.status_message = Some(message);
        self.status_expires_at = Some(now + Duration::from_millis(1800));
    }

    /// Applies a result only when its generation is still current.
    /// Returns true only for a successfully decoded image.
    pub fn apply_load_result(&mut self, result: LoadResult) -> bool {
        if result.session_id != self.current_session {
            return false;
        }
        self.current_path = Some(result.path);
        match result.result {
            Ok(image) => {
                self.current_image = Some(image);
                self.reset_view();
                self.status_message = None;
                self.status_expires_at = None;
                true
            }
            Err(error) => {
                self.current_image = None;
                self.status_message = Some(error.to_string());
                self.status_expires_at = Some(Instant::now() + Duration::from_millis(1800));
                false
            }
        }
    }

    pub fn effective_scale_filter(&self) -> ScaleFilterMode {
        match self.config.scale_filter {
            ScaleFilterMode::Smooth => ScaleFilterMode::Smooth,
            ScaleFilterMode::Nearest => ScaleFilterMode::Nearest,
            ScaleFilterMode::AutoNearestAbove200 => {
                if self.zoom >= 2.0 {
                    ScaleFilterMode::Nearest
                } else {
                    ScaleFilterMode::Smooth
                }
            }
        }
    }

    pub fn cycle_scale_filter(&mut self) -> ScaleFilterMode {
        self.config.scale_filter = match self.config.scale_filter {
            ScaleFilterMode::Smooth => ScaleFilterMode::Nearest,
            ScaleFilterMode::Nearest => ScaleFilterMode::AutoNearestAbove200,
            ScaleFilterMode::AutoNearestAbove200 => ScaleFilterMode::Smooth,
        };
        self.config.scale_filter
    }

    pub fn set_zoom(&mut self, value: f32) {
        if value.is_finite() {
            self.zoom = value.clamp(0.05, 64.0);
            self.fit_to_window = false;
        }
    }

    /// Resets the viewport to fit-to-window with centered pan. Used by the
    /// middle-click canvas gesture and the top-bar Fit button.
    pub fn reset_view(&mut self) {
        self.fit_to_window = true;
        self.zoom = 1.0;
        self.pan = [0.0, 0.0];
    }

    /// Shows the image at exactly 100% (1:1 pixels) with centered pan.
    /// Used by the top-bar 100% button; unlike [`Self::set_zoom`] it also
    /// recenters, so the full image is not left panned away.
    pub fn set_actual_size(&mut self) {
        self.fit_to_window = false;
        self.pan = [0.0, 0.0];
        self.zoom = 1.0;
    }

    pub fn note_activity(&mut self, now: Instant) {
        self.last_pointer_activity = now;
    }

    /// Chrome remains visible while the pointer, drawer, modal,
    /// annotation bar, or layer panel needs it. Otherwise it disappears
    /// when the configured idle interval expires.
    pub fn is_chrome_visible(&self, now: Instant, pointer_over_chrome: bool) -> bool {
        if pointer_over_chrome
            || self.show_details_drawer
            || self.show_settings_modal
            || self.show_annotation_bar
            || self.show_layer_panel
            || self.video_scrubbing
        {
            return true;
        }
        let idle = Duration::from_millis(self.config.ui_idle_hide_ms);
        match now.checked_duration_since(self.last_pointer_activity) {
            Some(elapsed) => elapsed < idle,
            None => true,
        }
    }
}

impl Default for ViewerState {
    fn default() -> Self {
        Self::new(AppConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::color::ColorMetadata;
    use viewer_core::media::PixelBuffer;

    fn image() -> DecodedImage {
        DecodedImage {
            buffer: std::sync::Arc::new(PixelBuffer::new(1, 1, vec![10, 20, 30, 255]).unwrap()),
            color: ColorMetadata::default(),
            source_format: "png".to_owned(),
            has_icc_profile: false,
            file_size_bytes: 4,
        }
    }

    fn result(session: u64, image: DecodedImage) -> LoadResult {
        LoadResult {
            session_id: SessionId::new(session),
            path: PathBuf::from("image.png"),
            result: Ok(image),
        }
    }

    #[test]
    fn apply_load_result_rejects_stale_and_accepts_latest() {
        let mut state = ViewerState::default();
        state.begin_load(SessionId::new(2), PathBuf::from("new.png"));
        assert!(!state.apply_load_result(result(1, image())));
        assert!(state.current_image.is_none());
        assert!(state.apply_load_result(result(2, image())));
        assert!(state.current_image.is_some());
        assert_eq!(state.current_session, SessionId::new(2));
    }

    #[test]
    fn reset_view_restores_fit_and_actual_size_shows_100_percent() {
        let mut state = ViewerState::default();
        state.set_zoom(3.5);
        state.pan = [40.0, -12.0];
        assert!(!state.fit_to_window);
        state.reset_view();
        assert!(state.fit_to_window);
        assert_eq!(state.zoom, 1.0);
        assert_eq!(state.pan, [0.0, 0.0]);
        state.set_zoom(2.0);
        state.pan = [9.0, 9.0];
        state.set_actual_size();
        assert!(!state.fit_to_window);
        assert_eq!(state.zoom, 1.0);
        assert_eq!(state.pan, [0.0, 0.0]);
    }

    #[test]
    fn auto_nearest_boundary_is_two_times_zoom() {
        let mut state = ViewerState::default();
        state.config.scale_filter = ScaleFilterMode::AutoNearestAbove200;
        state.zoom = 1.99;
        assert_eq!(state.effective_scale_filter(), ScaleFilterMode::Smooth);
        state.zoom = 2.0;
        assert_eq!(state.effective_scale_filter(), ScaleFilterMode::Nearest);
        state.config.scale_filter = ScaleFilterMode::Smooth;
        assert_eq!(state.effective_scale_filter(), ScaleFilterMode::Smooth);
        state.config.scale_filter = ScaleFilterMode::Nearest;
        assert_eq!(state.effective_scale_filter(), ScaleFilterMode::Nearest);
    }

    #[test]
    fn chrome_hides_after_idle_and_honors_overrides() {
        let mut state = ViewerState::default();
        let start = Instant::now();
        state.last_pointer_activity = start;
        assert!(state.is_chrome_visible(start + Duration::from_millis(2199), false));
        assert!(!state.is_chrome_visible(start + Duration::from_millis(2200), false));
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), true));
        state.show_details_drawer = true;
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), false));
        state.show_details_drawer = false;
        state.show_settings_modal = true;
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), false));
        state.show_settings_modal = false;
        state.show_annotation_bar = true;
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), false));
        state.show_annotation_bar = false;
        state.show_layer_panel = true;
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), false));
        state.show_layer_panel = false;
        assert!(!state.is_chrome_visible(start + Duration::from_secs(10), false));
    }

    #[test]
    fn video_scrubbing_keeps_chrome_visible_and_defaults_false() {
        assert!(!ViewerState::default().video_scrubbing);
        let mut state = ViewerState::default();
        let start = Instant::now();
        state.last_pointer_activity = start;
        state.video_scrubbing = true;
        assert!(state.is_chrome_visible(start + Duration::from_secs(10), false));
        state.video_scrubbing = false;
        assert!(!state.is_chrome_visible(start + Duration::from_secs(10), false));
    }

    #[test]
    fn new_applies_user_shortcuts_and_skips_invalid_overrides() {
        let mut config = AppConfig::default();
        config
            .shortcuts
            .insert("mpc-be.copy_image".to_owned(), "Ctrl+Alt+C".to_owned());
        config
            .shortcuts
            .insert("mpc-be.text_tool".to_owned(), "Space".to_owned());
        config
            .shortcuts
            .insert("unknown.command".to_owned(), "X".to_owned());
        config
            .shortcuts
            .insert("mpc-be.mute".to_owned(), "   ".to_owned());

        let state = ViewerState::new(config);

        assert_eq!(
            state
                .commands
                .find_by_binding("Ctrl+Alt+C")
                .map(|meta| meta.id.as_str()),
            Some("mpc-be.copy_image")
        );
        assert!(state.commands.find_by_binding("Ctrl+C").is_none());
        assert_eq!(
            state
                .commands
                .find_by_binding("Space")
                .map(|meta| meta.id.as_str()),
            Some("mpc-be.play_pause")
        );
        assert!(state.commands.find_by_binding("X").is_none());
        assert_eq!(
            state
                .commands
                .find(&viewer_core::command::CommandId::new("mpc-be.mute"))
                .map(|meta| meta.binding.as_str()),
            Some("M")
        );
    }
}
