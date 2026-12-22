use music_protocol::PlayerState;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq)]
pub enum PlaybackCommand {
    SetVolume(f64),
    Load { url: String, start_seconds: f64 },
    SetPaused(bool),
    Stop,
    SeekAbsolute(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOutcome {
    pub accepted: bool,
    pub commands: Vec<PlaybackCommand>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ControlSnapshot {
    pub on: bool,
    pub volume: f64,
    pub is_playing: bool,
    pub track_id: Option<i64>,
}

#[derive(Debug)]
pub struct Reconciler {
    server_url: String,
    client_id: String,
    respect_console: bool,
    local_on: bool,
    local_volume: f64,
    state: Option<PlayerState>,
    received_at: std::time::Instant,
    loaded_url: Option<String>,
    last_epoch: Option<i64>,
    /// Set while this output is switched off: the room may move on meanwhile,
    /// so the next start must seek to where the server is.
    resync_position: bool,
    has_state_this_connection: bool,
}

impl Reconciler {
    #[must_use]
    pub fn new(
        server_url: String,
        client_id: String,
        respect_console: bool,
        local_on: bool,
        local_volume: f64,
    ) -> Self {
        Self {
            server_url: server_url.trim_end_matches('/').to_owned(),
            client_id,
            respect_console,
            local_on,
            local_volume: clamp01(local_volume),
            state: None,
            received_at: std::time::Instant::now(),
            loaded_url: None,
            last_epoch: None,
            resync_position: false,
            has_state_this_connection: false,
        }
    }

    pub const fn begin_connection(&mut self) {
        self.has_state_this_connection = false;
    }

    pub fn on_state(&mut self, state: PlayerState) -> ReconcileOutcome {
        if self.has_state_this_connection
            && self
                .state
                .as_ref()
                .is_some_and(|current| state.revision < current.revision)
        {
            return ReconcileOutcome {
                accepted: false,
                commands: Vec::new(),
            };
        }
        // Local toggles may use a cached snapshot while the socket reconnects.
        // Consume this first-frame correction only on a fresh publication.
        self.resync_position |= !self.has_state_this_connection;
        self.received_at = std::time::Instant::now();
        self.state = Some(state);
        self.has_state_this_connection = true;
        ReconcileOutcome {
            accepted: true,
            commands: self.reconcile(0.0),
        }
    }

    pub fn set_local(&mut self, on: Option<bool>, volume: Option<f64>) -> Vec<PlaybackCommand> {
        if let Some(on) = on {
            self.local_on = on;
        }
        if let Some(volume) = volume {
            self.local_volume = clamp01(volume);
        }
        self.reconcile(self.received_at.elapsed().as_secs_f64())
    }

    #[must_use]
    pub fn output_volume(&self, event_volume: f64) -> f64 {
        let server_volume = self.state.as_ref().map_or(1.0, |state| {
            state
                .device_volumes
                .get(&self.client_id)
                .copied()
                .unwrap_or(state.default_device_volume)
        });
        clamp01(event_volume) * clamp01(server_volume) * self.local_volume
    }

    #[must_use]
    pub fn control_snapshot(&self) -> ControlSnapshot {
        let (track_id, is_playing) = self.active_lane();
        ControlSnapshot {
            on: self.local_on,
            volume: self.local_volume,
            is_playing,
            track_id,
        }
    }

    /// The track a position report would describe, or `None` when this
    /// output may not report: only an active output that is playing does.
    #[must_use]
    pub fn position_report_track(&self) -> Option<(i64, i64)> {
        let state = self.state.as_ref()?;
        let (track_id, playing) = self.active_lane();
        let active = state
            .active_output_device_ids
            .iter()
            .any(|device_id| device_id == &self.client_id);
        track_id
            .filter(|_| self.has_state_this_connection && self.local_on && playing && active)
            .map(|id| (id, state.position_epoch))
    }

    /// Whether this output plays by its local switch alone, which the server
    /// cannot tell from its active outputs.
    #[must_use]
    pub const fn local_output(&self) -> bool {
        self.local_on && !self.respect_console
    }

    #[must_use]
    pub fn sfx_allowed(&self) -> bool {
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        self.local_on
            && (!self.respect_console
                || state
                    .active_output_device_ids
                    .iter()
                    .any(|device_id| device_id == &self.client_id))
    }

    fn reconcile(&mut self, elapsed_seconds: f64) -> Vec<PlaybackCommand> {
        let Some(state) = self.state.as_ref() else {
            return Vec::new();
        };
        let (track_id, playing, position_ms) = if let Some(interrupt) = state.interrupt.as_ref() {
            (
                Some(interrupt.current_track_id),
                true,
                interrupt.position_ms,
            )
        } else {
            (
                state.ambient.current_track_id,
                state.is_playing,
                state.ambient.position_ms,
            )
        };
        let console_on = state
            .active_output_device_ids
            .iter()
            .any(|device_id| device_id == &self.client_id);
        let on = self.local_on && (!self.respect_console || console_on);
        let mut commands = vec![PlaybackCommand::SetVolume(self.output_volume(1.0))];
        if !on {
            self.resync_position = true;
        }
        if !on || track_id.is_none() || !playing {
            if track_id.is_none() {
                commands.push(PlaybackCommand::Stop);
                self.loaded_url = None;
            } else {
                commands.push(PlaybackCommand::SetPaused(true));
            }
            return commands;
        }

        let track_id = track_id.unwrap_or_default();
        let url = self.stream_url(track_id);
        let start_seconds = nonnegative_seconds(position_ms) + elapsed_seconds;
        if self.loaded_url.as_deref() != Some(&url) {
            commands.push(PlaybackCommand::Load {
                url: url.clone(),
                start_seconds,
            });
            self.loaded_url = Some(url);
        } else {
            if self.resync_position
                || self
                    .last_epoch
                    .is_some_and(|epoch| epoch != state.position_epoch)
            {
                commands.push(PlaybackCommand::SeekAbsolute(start_seconds));
            }
            commands.push(PlaybackCommand::SetPaused(false));
        }
        self.resync_position = false;
        self.last_epoch = Some(state.position_epoch);
        commands
    }

    fn active_lane(&self) -> (Option<i64>, bool) {
        self.state.as_ref().map_or((None, false), |state| {
            state.interrupt.as_ref().map_or(
                (state.ambient.current_track_id, state.is_playing),
                |interrupt| (Some(interrupt.current_track_id), true),
            )
        })
    }

    fn stream_url(&self, track_id: i64) -> String {
        format!("{}/api/library/tracks/{track_id}/stream", self.server_url)
    }
}

fn clamp01(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn nonnegative_seconds(position_ms: i64) -> f64 {
    (position_ms.max(0) as f64) / 1_000.0
}

#[cfg(test)]
mod tests {
    use music_protocol::{AmbientState, InterruptState};

    use super::*;

    fn state(revision: i64, track_id: i64, position_ms: i64, epoch: i64) -> PlayerState {
        PlayerState {
            revision,
            position_epoch: epoch,
            is_playing: true,
            ambient: AmbientState {
                current_track_id: Some(track_id),
                position_ms,
                ..AmbientState::default()
            },
            ..PlayerState::default()
        }
    }

    fn reconciler() -> Reconciler {
        Reconciler::new(
            "http://music.test/".to_owned(),
            "headless-fixture".to_owned(),
            false,
            true,
            0.5,
        )
    }

    #[test]
    fn seeks_only_for_track_changes_and_position_epochs() {
        let mut reconciler = reconciler();
        let first = reconciler.on_state(state(1, 7, 5_000, 2));
        assert!(first.commands.contains(&PlaybackCommand::Load {
            url: "http://music.test/api/library/tracks/7/stream".to_owned(),
            start_seconds: 5.0,
        }));

        let clock_only = reconciler.on_state(state(2, 7, 9_000, 2));
        assert!(
            !clock_only
                .commands
                .iter()
                .any(|command| matches!(command, PlaybackCommand::SeekAbsolute(_)))
        );

        let seek = reconciler.on_state(state(3, 7, 2_500, 3));
        assert!(seek.commands.contains(&PlaybackCommand::SeekAbsolute(2.5)));
    }

    #[test]
    fn switching_back_on_seeks_to_where_the_room_is() {
        let mut reconciler = reconciler();
        reconciler.on_state(state(1, 7, 5_000, 2));
        assert_eq!(
            reconciler.set_local(Some(false), None).last(),
            Some(&PlaybackCommand::SetPaused(true))
        );
        // The room played on for a minute while this output was off.
        reconciler.on_state(state(2, 7, 65_000, 2));
        let back_on = reconciler.set_local(Some(true), None);
        assert!(back_on.iter().any(
            |cmd| matches!(cmd, PlaybackCommand::SeekAbsolute(pos) if (65.0..66.0).contains(pos))
        ));
        assert_eq!(back_on.last(), Some(&PlaybackCommand::SetPaused(false)));

        // A plain server pause and resume keeps the position it paused at.
        let mut paused = state(3, 7, 66_000, 2);
        paused.is_playing = false;
        reconciler.on_state(paused);
        let resumed = reconciler.on_state(state(4, 7, 66_000, 2));
        assert!(
            !resumed
                .commands
                .iter()
                .any(|command| matches!(command, PlaybackCommand::SeekAbsolute(_)))
        );
    }

    #[test]
    fn local_resume_projects_time_and_rejoin_corrects_the_same_epoch_once() {
        let mut output = reconciler();
        output.on_state(state(6, 7, 5000, 2));
        output.set_local(Some(false), None);
        output.begin_connection();
        output.received_at -= std::time::Duration::from_secs(60);
        let resume = output.set_local(Some(true), None);
        assert!(resume.iter().any(
            |cmd| matches!(cmd, PlaybackCommand::SeekAbsolute(pos) if (65.0..66.0).contains(pos))
        ));
        let fresh = output.on_state(state(1, 7, 68100, 2));
        assert!(
            fresh
                .commands
                .contains(&PlaybackCommand::SeekAbsolute(68.1))
        );
        assert!(
            !output
                .on_state(state(2, 7, 69999, 2))
                .commands
                .iter()
                .any(|cmd| matches!(cmd, PlaybackCommand::SeekAbsolute(_)))
        );
    }

    #[test]
    fn reports_name_the_playing_track_only_as_an_active_output() {
        let mut reconciler = reconciler();
        let mut current = state(1, 7, 0, 1);
        reconciler.on_state(current.clone());
        assert_eq!(reconciler.position_report_track(), None);
        assert!(reconciler.local_output());

        current.revision = 2;
        current
            .active_output_device_ids
            .push("headless-fixture".to_owned());
        reconciler.on_state(current);
        assert_eq!(reconciler.position_report_track(), Some((7, 1)));
        reconciler.set_local(Some(false), None);
        assert_eq!(reconciler.position_report_track(), None);
        assert!(!reconciler.local_output());
    }

    #[test]
    fn rejects_stale_revisions_only_within_one_connection() {
        let mut reconciler = reconciler();
        assert!(reconciler.on_state(state(5, 7, 0, 1)).accepted);
        assert!(!reconciler.on_state(state(4, 8, 0, 2)).accepted);
        reconciler.begin_connection();
        assert!(reconciler.on_state(state(1, 8, 0, 2)).accepted);
    }

    #[test]
    fn interrupt_wins_and_console_activation_is_an_optional_gate() {
        let mut reconciler = Reconciler::new(
            "http://music.test".to_owned(),
            "device".to_owned(),
            true,
            true,
            1.0,
        );
        let mut current = state(1, 7, 0, 1);
        current.interrupt = Some(InterruptState {
            current_track_id: 99,
            queue: Vec::new(),
            position_ms: 1_250,
            position_anchored_at: None,
            return_to_ambient: true,
            fade_in_ms: 0,
            fade_out_ms: 0,
            duck_to: None,
        });
        let off = reconciler.on_state(current.clone());
        assert!(off.commands.contains(&PlaybackCommand::SetPaused(true)));
        current.revision = 2;
        current.active_output_device_ids.push("device".to_owned());
        let on = reconciler.on_state(current);
        assert!(on.commands.contains(&PlaybackCommand::Load {
            url: "http://music.test/api/library/tracks/99/stream".to_owned(),
            start_seconds: 1.25,
        }));
    }

    #[test]
    fn uses_its_own_absolute_volume_or_the_default() {
        let mut reconciler = reconciler();
        let mut current = state(1, 7, 0, 1);
        current.default_device_volume = 0.8;
        reconciler.on_state(current.clone());
        assert_eq!(reconciler.output_volume(0.5), 0.2);
        current.revision = 2;
        current
            .device_volumes
            .insert("headless-fixture".to_owned(), 0.4);
        reconciler.on_state(current);
        assert_eq!(reconciler.output_volume(0.5), 0.1);
    }
}
