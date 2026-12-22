use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use utoipa::ToSchema;

use crate::scalar::{
    BoundedText, CrossfadeMillis, FadeMillis, LoopIntervalSeconds, NonNegativeI64, ProtocolVersion,
    RequiredNullableString, UnitInterval,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoopMode {
    #[default]
    Off,
    Follow,
    Queue,
    Track,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShuffleMode {
    #[default]
    Off,
    Random,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrossfadeType {
    #[default]
    Linear,
    EqualPower,
    Cut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(rename = "CanonicalClientAction")]
pub enum ClientAction {
    Register {
        #[ts(type = "string")]
        name: BoundedText<1, 128>,
        #[ts(type = "string")]
        client_id: BoundedText<1, 64>,
        #[ts(type = "number")]
        protocol_version: ProtocolVersion,
        /// The device plays by its own local switch even while it is not an
        /// active output, so the server knows someone is still listening.
        #[serde(default)]
        local_output: bool,
    },
    Pause,
    Resume,
    SetActiveMode {
        #[ts(type = "string | null")]
        mode_id: RequiredNullableString,
    },
    SetActiveOutputs {
        #[serde(default)]
        device_ids: Vec<String>,
    },
    SetDeviceVolume {
        #[ts(type = "string")]
        device_id: BoundedText<1, 64>,
        #[ts(type = "number")]
        volume: UnitInterval,
    },
    PositionReport {
        /// Media occurrence captured when playback or a seek started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "number | null")]
        position_epoch: Option<NonNegativeI64>,
        #[ts(type = "number")]
        position_ms: NonNegativeI64,
        /// The track the position belongs to; a report for a track the
        /// server has already left is ignored.
        #[serde(default)]
        track_id: Option<i64>,
    },
    AmbientPlayTrack {
        track_id: i64,
    },
    AmbientSetQueue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_queue: Option<Vec<i64>>,
        #[serde(default)]
        track_ids: Vec<i64>,
    },
    AmbientJumpQueue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_queue: Option<Vec<i64>>,
        #[ts(type = "number")]
        position: NonNegativeI64,
    },
    AmbientEnqueue {
        track_id: i64,
        position: Option<i64>,
    },
    AmbientClearQueue,
    AmbientSkipNext {
        /// Media occurrence captured when playback or a seek started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "number | null")]
        position_epoch: Option<NonNegativeI64>,
        from_track_id: Option<i64>,
    },
    AmbientSkipPrev,
    AmbientSeek {
        #[ts(type = "number")]
        position_ms: NonNegativeI64,
    },
    AmbientSetLoop {
        #[serde(rename = "loop")]
        loop_mode: LoopMode,
    },
    AmbientSetShuffle {
        shuffle: ShuffleMode,
    },
    AmbientStop,
    AmbientPlayPlaylist {
        playlist_id: i64,
        #[serde(default)]
        #[ts(type = "number")]
        start_index: NonNegativeI64,
    },
    AmbientPlayFolder {
        #[serde(default)]
        #[ts(type = "string")]
        path: BoundedText<0, 1024>,
        #[serde(default)]
        #[ts(type = "number")]
        start_index: NonNegativeI64,
    },
    SetActiveSoundboard {
        #[ts(type = "string | null")]
        soundboard_id: RequiredNullableString,
    },
    SetActivePresets {
        #[serde(default)]
        preset_ids: Vec<String>,
    },
    SetCrossfade {
        #[ts(type = "number")]
        crossfade_ms: CrossfadeMillis,
        crossfade_type: Option<CrossfadeType>,
    },
    FireInterruptTrack {
        #[ts(type = "number | null")]
        duck_to: Option<UnitInterval>,
        track_id: i64,
        #[serde(default = "default_true")]
        return_to_ambient: bool,
        #[serde(default)]
        #[ts(type = "number")]
        fade_in_ms: FadeMillis,
        #[serde(default)]
        #[ts(type = "number")]
        fade_out_ms: FadeMillis,
    },
    FireInterruptPlaylist {
        playlist_id: i64,
        #[serde(default = "default_true")]
        return_to_ambient: bool,
        #[serde(default)]
        #[ts(type = "number")]
        fade_in_ms: FadeMillis,
        #[serde(default)]
        #[ts(type = "number")]
        fade_out_ms: FadeMillis,
        #[ts(type = "number | null")]
        duck_to: Option<UnitInterval>,
    },
    InterruptSkipNext {
        /// Media occurrence captured when playback or a seek started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(type = "number | null")]
        position_epoch: Option<NonNegativeI64>,
        from_track_id: Option<i64>,
    },
    InterruptSeek {
        #[ts(type = "number")]
        position_ms: NonNegativeI64,
    },
    CancelInterrupt,
    FireSfx {
        #[ts(type = "string")]
        soundboard_id: BoundedText<1, 128>,
        #[ts(type = "string")]
        item_path: BoundedText<1, 512>,
        #[serde(default)]
        #[ts(type = "number")]
        volume: UnitInterval,
    },
    StartLoop {
        #[ts(type = "string")]
        id: BoundedText<1, 64>,
        #[ts(type = "string")]
        name: BoundedText<1, 128>,
        #[ts(type = "string")]
        soundboard_id: BoundedText<1, 128>,
        #[ts(type = "string")]
        item_path: BoundedText<1, 512>,
        #[ts(type = "number")]
        interval_s: LoopIntervalSeconds,
        #[serde(default)]
        #[ts(type = "number")]
        volume: UnitInterval,
    },
    StopLoop {
        #[ts(type = "string")]
        id: BoundedText<1, 64>,
    },
    FireCue {
        #[ts(type = "string")]
        cue_id: BoundedText<1, 128>,
    },
}

const fn default_true() -> bool {
    true
}

impl ClientAction {
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Register { .. } => "register",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::SetActiveMode { .. } => "set_active_mode",
            Self::SetActiveOutputs { .. } => "set_active_outputs",
            Self::SetDeviceVolume { .. } => "set_device_volume",
            Self::PositionReport { .. } => "position_report",
            Self::AmbientPlayTrack { .. } => "ambient_play_track",
            Self::AmbientSetQueue { .. } => "ambient_set_queue",
            Self::AmbientJumpQueue { .. } => "ambient_jump_queue",
            Self::AmbientEnqueue { .. } => "ambient_enqueue",
            Self::AmbientClearQueue => "ambient_clear_queue",
            Self::AmbientSkipNext { .. } => "ambient_skip_next",
            Self::AmbientSkipPrev => "ambient_skip_prev",
            Self::AmbientSeek { .. } => "ambient_seek",
            Self::AmbientSetLoop { .. } => "ambient_set_loop",
            Self::AmbientSetShuffle { .. } => "ambient_set_shuffle",
            Self::AmbientStop => "ambient_stop",
            Self::AmbientPlayPlaylist { .. } => "ambient_play_playlist",
            Self::AmbientPlayFolder { .. } => "ambient_play_folder",
            Self::SetActiveSoundboard { .. } => "set_active_soundboard",
            Self::SetActivePresets { .. } => "set_active_presets",
            Self::SetCrossfade { .. } => "set_crossfade",
            Self::FireInterruptTrack { .. } => "fire_interrupt_track",
            Self::FireInterruptPlaylist { .. } => "fire_interrupt_playlist",
            Self::InterruptSkipNext { .. } => "interrupt_skip_next",
            Self::InterruptSeek { .. } => "interrupt_seek",
            Self::CancelInterrupt => "cancel_interrupt",
            Self::FireSfx { .. } => "fire_sfx",
            Self::StartLoop { .. } => "start_loop",
            Self::StopLoop { .. } => "stop_loop",
            Self::FireCue { .. } => "fire_cue",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::io;

    use serde::Deserialize;
    use serde_json::Value;

    use super::ClientAction;

    const CORPUS: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contracts/fixtures/websocket-actions.examples.json"
    ));

    #[derive(Deserialize)]
    struct Corpus {
        action_types: Vec<String>,
        invalid: Vec<InvalidCase>,
        valid: Vec<ValidCase>,
    }

    #[derive(Deserialize)]
    struct InvalidCase {
        id: String,
        input: Value,
    }

    #[derive(Deserialize)]
    struct ValidCase {
        canonical: Value,
        id: String,
        input: Value,
    }

    #[test]
    fn occurrence_and_queue_guards_are_additive() -> Result<(), Box<dyn Error>> {
        for action in [
            serde_json::json!({"type":"ambient_skip_next","from_track_id":2,"position_epoch":8}),
            serde_json::json!({"type":"interrupt_skip_next","from_track_id":2,"position_epoch":9}),
            serde_json::json!({"type":"position_report","track_id":2,"position_ms":0,"position_epoch":10}),
            serde_json::json!({"type":"ambient_set_queue","track_ids":[3],"expected_queue":[3,3]}),
            serde_json::json!({"type":"ambient_jump_queue","position":1,"expected_queue":[3,3]}),
        ] {
            assert_eq!(
                serde_json::to_value(ClientAction::from_value(action.clone())?)?,
                action
            );
        }
        assert!(
            ClientAction::from_value(
                serde_json::json!({"type":"ambient_skip_next","position_epoch":-1})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn action_corpus_round_trips_canonically() -> Result<(), Box<dyn Error>> {
        let corpus: Corpus = serde_json::from_str(CORPUS)?;
        let mut kinds = BTreeSet::new();

        for case in corpus.valid {
            let action = ClientAction::from_value(case.input).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{}: {error}", case.id))
            })?;
            kinds.insert(action.kind().to_owned());
            assert_eq!(serde_json::to_value(action)?, case.canonical, "{}", case.id);
        }

        assert_eq!(
            kinds,
            corpus.action_types.into_iter().collect::<BTreeSet<_>>()
        );
        Ok(())
    }

    #[test]
    fn action_rejection_corpus_is_rejected() -> Result<(), Box<dyn Error>> {
        let corpus: Corpus = serde_json::from_str(CORPUS)?;
        for case in corpus.invalid {
            assert!(
                ClientAction::from_value(case.input).is_err(),
                "accepted rejected case {}",
                case.id
            );
        }
        Ok(())
    }
}
