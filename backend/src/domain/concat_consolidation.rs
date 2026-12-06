//! Admission and isolated render input for baking selected video clips.
use super::composition::{Composition, CompositionClipId, CompositionTrack, FrameRateRatio};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;

pub struct Consolidation {
    pub render: Composition,
    pub survivor: CompositionClipId,
    pub start_tick: u64,
    pub end_tick: u64,
}

pub fn plan(document: &Composition, ids: &[CompositionClipId]) -> Result<Consolidation> {
    document.validate_native_surface()?;
    let selected: BTreeSet<_> = ids.iter().collect();
    ensure!(
        selected.len() == ids.len() && selected.len() >= 2,
        "Select at least two distinct clips"
    );
    if let Some(metadata) = &document.metadata {
        ensure!(
            metadata.clip_links.values().all(|group| {
                !group.iter().any(|member| selected.contains(member))
                    || group.iter().all(|member| selected.contains(member))
            }),
            "Select all linked clips before consolidation"
        );
    }
    let (lane_index, lane) = document.tracks.iter().enumerate().find(|(_, track)| {
        matches!(track, CompositionTrack::Video { clips, .. } if clips.iter().any(|clip| selected.contains(&clip.id)))
    }).context("Select video clips from one track")?;
    let CompositionTrack::Video {
        clips,
        hidden,
        locked,
        transitions,
        ..
    } = lane
    else {
        unreachable!("video track selected")
    };
    ensure!(
        !hidden && !locked,
        "Consolidation requires a visible unlocked track"
    );
    let mut spans = clips
        .iter()
        .filter(|clip| selected.contains(&clip.id))
        .map(|clip| {
            Ok((
                clip.placement.timeline_start_tick,
                clip.placement.timeline_end_tick()?,
                clip,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        spans.len() == selected.len(),
        "Select video clips from one track"
    );
    ensure!(
        spans.iter().all(|(_, _, clip)| clip.enabled),
        "Select enabled video clips"
    );
    for (_, _, clip) in &spans {
        ensure!(
            !super::project_media_fill::visual_dependency(&serde_json::to_value(&clip.effects)?),
            "Consolidation cannot isolate a clip that depends on another track"
        );
    }
    spans.sort_by_key(|&(start, _, _)| start);
    let (start_tick, _, first) = spans[0];
    let end_tick = spans.last().unwrap().1;
    ensure!(
        spans.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "Selected clips overlap"
    );

    let rate = document.canvas.frame_rate();
    ensure!(
        rate.numerator > 0 && rate.denominator > 0,
        "invalid composition frame rate"
    );
    let frame = |tick| frame_index(document.time_base, rate, tick);
    ensure!(
        frame_boundary(document.time_base, rate, start_tick) == Some(start_tick),
        "Align the selection start to the frame grid before consolidation"
    );
    // Nested export samples at floor(index * frame_period) from start_tick.
    // Count samples strictly before each boundary of the half-open clip.
    let samples_before = |tick: u64| {
        (u128::from(tick - start_tick) * u128::from(rate.numerator))
            .div_ceil(u128::from(document.time_base) * u128::from(rate.denominator))
    };
    let rendered_end = |start, end| frame(start) + frame(end - start);
    ensure!(
        // Nearest-frame rounding alone lets a sub-frame clip occupy zero
        // exported frames; it would silently disappear from the bake.
        spans
            .iter()
            .all(|&(start, end, _)| frame(end) > frame(start)
                && samples_before(end) > samples_before(start))
            && spans
                .iter()
                .map(|&(start, end, _)| rendered_end(start, end))
                .max()
                == Some(rendered_end(start_tick, end_tick))
            && spans
                .windows(2)
                .all(|pair| rendered_end(pair[0].0, pair[0].1) <= frame(pair[1].0)),
        "Align clip boundaries to the frame grid before consolidation"
    );
    let overlaps = |start, end| start < end_tick && end > start_tick;
    for clip in clips.iter().filter(|clip| !selected.contains(&clip.id)) {
        ensure!(
            !overlaps(
                clip.placement.timeline_start_tick,
                clip.placement.timeline_end_tick()?
            ),
            "Select every clip inside the span"
        );
    }
    for track in &document.tracks {
        if let CompositionTrack::Audio { clips, .. } = track {
            ensure!(
                clips.iter().all(|clip| !clip
                    .detached_from
                    .as_ref()
                    .is_some_and(|id| selected.contains(id))),
                "Reattach detached audio before consolidation"
            );
        }
    }
    for transition in transitions {
        let outgoing = transition
            .from_clip_id
            .as_ref()
            .is_some_and(|id| selected.contains(id));
        let incoming = transition
            .to_clip_id
            .as_ref()
            .is_some_and(|id| selected.contains(id));
        ensure!(outgoing == incoming, "Include both sides of a transition");
    }
    for track in &document.tracks[lane_index + 1..] {
        let lower_content = match track {
            CompositionTrack::Video {
                hidden: false,
                clips,
                ..
            } => clips.iter().any(|clip| {
                clip.enabled
                    && overlaps(
                        clip.placement.timeline_start_tick,
                        clip.placement.timeline_end_tick().unwrap_or(u64::MAX),
                    )
            }),
            CompositionTrack::Image {
                hidden: false,
                clips,
                ..
            } => clips.iter().any(|clip| {
                clip.enabled
                    && overlaps(
                        clip.timeline_start_tick,
                        clip.timeline_start_tick.saturating_add(clip.duration_ticks),
                    )
            }),
            CompositionTrack::Text {
                hidden: false,
                clips,
                ..
            } => clips.iter().any(|clip| {
                clip.enabled && overlaps(clip.timeline_start_tick, clip.timeline_end_tick)
            }),
            CompositionTrack::Graphic {
                hidden: false,
                clips,
                ..
            } => clips.iter().any(|clip| {
                clip.enabled && overlaps(clip.timeline_start_tick, clip.timeline_end_tick)
            }),
            CompositionTrack::Color {
                hidden: false,
                clips,
                ..
            } => clips.iter().any(|clip| {
                clip.enabled && overlaps(clip.timeline_start_tick, clip.timeline_end_tick)
            }),
            _ => false,
        };
        ensure!(
            !lower_content,
            "Consolidation would cover visible content below the selected track"
        );
    }

    let mut layer = lane.clone();
    if let CompositionTrack::Video {
        clips, transitions, ..
    } = &mut layer
    {
        clips.retain(|clip| selected.contains(&clip.id));
        transitions.retain(|transition| {
            transition
                .to_clip_id
                .as_ref()
                .is_some_and(|id| selected.contains(id))
        });
    }
    let mut render = document.clone();
    render.tracks = vec![layer];
    render.caption_tracks.clear();
    if let Some(metadata) = &mut render.metadata {
        metadata.caption_text_tracks.clear();
        metadata.concat_lane_groups.clear();
        metadata.clip_links.clear();
        metadata
            .media_versions
            .retain(|id, _| selected.contains(id));
        metadata.clip_names.retain(|id, _| selected.contains(id));
    }
    render.validate_native_surface()?;
    Ok(Consolidation {
        render,
        survivor: first.id.clone(),
        start_tick,
        end_tick,
    })
}

/// Absolute composition frame index for a timeline tick (nearest frame).
fn frame_index(time_base: u32, rate: FrameRateRatio, tick: u64) -> u128 {
    let denominator = u128::from(time_base) * u128::from(rate.denominator);
    (u128::from(tick) * u128::from(rate.numerator) + denominator / 2) / denominator
}

/// Tick of the nearest frame boundary, if it is representable in microseconds.
///
/// The export clock samples frame zero at the requested start tick. A
/// selection that begins inside a frame is therefore baked from a different
/// instant than the composition grid and would shift by up to one frame when
/// the baked clip replaces the selection.
fn frame_boundary(time_base: u32, rate: FrameRateRatio, tick: u64) -> Option<u64> {
    let index = frame_index(time_base, rate, tick);
    let boundary = index
        .checked_mul(u128::from(time_base))?
        .checked_mul(u128::from(rate.denominator))?
        / u128::from(rate.numerator);
    u64::try_from(boundary).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rate(numerator: u32, denominator: u32) -> FrameRateRatio {
        FrameRateRatio {
            numerator,
            denominator,
        }
    }

    fn clip(id: &str, start: u64) -> serde_json::Value {
        json!({
            "id": id, "sourceId": "source", "enabled": true,
            "placement": {
                "timelineStartTick": start,
                "sourceInTick": 0,
                "sourceOutTick": 80_000,
                "speed": 1,
            },
            "transform": {
                "x": {"mode": "constant", "value": 0},
                "y": {"mode": "constant", "value": 0},
                "scaleX": {"mode": "constant", "value": 1},
                "scaleY": {"mode": "constant", "value": 1},
                "rotationDegrees": {"mode": "constant", "value": 0},
                "anchorX": 0.5,
                "anchorY": 0.5,
            },
            "opacity": {"mode": "constant", "value": 1},
            "blendMode": "normal",
        })
    }

    fn document() -> Composition {
        serde_json::from_value(json!({
            "schemaVersion": 1, "timeBase": 1_000_000,
            "canvas": {
                "width": 16, "height": 8, "fpsMilli": 25_000,
                "background": {"red": 0, "green": 0, "blue": 0, "alpha": 1},
            },
            "sources": {
                "source": {
                    "id": "source", "kind": "video", "durationTicks": 1_000_000,
                    "width": 16, "height": 8, "hasAudio": false,
                },
                "audio-source": {
                    "id": "audio-source", "kind": "audio", "durationTicks": 1_000_000,
                    "width": 0, "height": 0, "hasAudio": true,
                },
            },
            "tracks": [{
                "kind": "video", "id": "videos", "name": "Video",
                "hidden": false, "muted": false, "locked": false,
                "transitions": [],
                "clips": [clip("first", 0), clip("last", 200_000)],
            }],
        }))
        .expect("valid consolidation fixture")
    }

    fn selected() -> Vec<CompositionClipId> {
        vec![
            CompositionClipId::parse("first").unwrap(),
            CompositionClipId::parse("last").unwrap(),
        ]
    }

    #[test]
    fn plan_isolates_the_selected_gap() {
        let plan = plan(&document(), &selected()).unwrap();
        assert_eq!(plan.start_tick, 0);
        assert_eq!(plan.end_tick, 280_000);
        assert_eq!(plan.render.tracks.len(), 1);
        let CompositionTrack::Video { clips, .. } = &plan.render.tracks[0] else {
            panic!("selected video lane")
        };
        assert_eq!(clips.len(), 2);
    }

    #[test]
    fn plan_rejects_overlapping_selected_clips() {
        let mut document = document();
        let CompositionTrack::Video { clips, .. } = &mut document.tracks[0] else {
            unreachable!()
        };
        clips[1].placement.timeline_start_tick = 60_000;
        let error = plan(&document, &selected()).err().expect("overlap refused");
        assert!(error.to_string().contains("overlap"), "{}", error);
    }

    #[test]
    fn plan_rejects_a_selection_that_starts_inside_a_frame() {
        let mut document = document();
        let CompositionTrack::Video { clips, .. } = &mut document.tracks[0] else {
            unreachable!()
        };
        clips[0].placement.timeline_start_tick = 21_000;
        let error = plan(&document, &selected())
            .err()
            .expect("start inside a frame refused");
        assert!(error.to_string().contains("frame grid"), "{}", error);
    }

    #[test]
    fn plan_rejects_a_clip_between_export_samples() {
        let mut document = document();
        let CompositionTrack::Video { clips, .. } = &mut document.tracks[0] else {
            unreachable!()
        };
        // At 25 fps the neighboring samples are at 80 ms and 120 ms.
        clips[1].placement.timeline_start_tick = 90_000;
        clips[1].placement.source_out_tick = 21_000;
        let error = plan(&document, &selected()).err().expect("unsampled clip");
        assert!(error.to_string().contains("frame grid"), "{error}");
    }

    #[test]
    fn plan_rejects_visible_content_below_the_selected_lane() {
        let mut document = document();
        let lower: CompositionTrack = serde_json::from_value(json!({
            "kind": "video", "id": "lower", "name": "Lower",
            "hidden": false, "muted": false, "locked": false,
            "transitions": [], "clips": [clip("lower", 0)],
        }))
        .unwrap();
        document.tracks.push(lower);
        let error = plan(&document, &selected())
            .err()
            .expect("covered lower content refused");
        assert!(error.to_string().contains("content below"), "{}", error);
    }

    #[test]
    fn plan_rejects_detached_audio_before_baking() {
        let mut document = document();
        let audio: CompositionTrack = serde_json::from_value(json!({
            "kind": "audio", "id": "audio", "name": "Audio",
            "muted": false, "solo": false, "locked": false,
            "clips": [{
                "id": "detached", "sourceId": "audio-source", "detachedFrom": "first",
                "placement": {
                    "timelineStartTick": 0, "sourceInTick": 0,
                    "sourceOutTick": 80_000, "speed": 1,
                },
                "gain": {"mode": "constant", "value": 1},
                "pan": {"mode": "constant", "value": 0},
                "fadeInTicks": 0,
                "fadeOutTicks": 0,
            }],
        }))
        .unwrap();
        document.tracks.push(audio);
        let error = plan(&document, &selected())
            .err()
            .expect("detached audio refused");
        assert!(error.to_string().contains("detached audio"), "{}", error);
    }

    #[test]
    fn a_sub_frame_clip_does_not_occupy_a_frame() {
        let at_25 = rate(25, 1);
        assert!(frame_index(1_000_000, at_25, 21_000) > frame_index(1_000_000, at_25, 0));
        // [21ms, 40ms) starts and ends inside the same 25 fps frame.
        assert_eq!(
            frame_index(1_000_000, at_25, 40_000),
            frame_index(1_000_000, at_25, 21_000)
        );
    }

    #[test]
    fn exact_frame_boundaries_occupy_frames() {
        let at_25 = rate(25, 1);
        assert_eq!(frame_index(1_000_000, at_25, 40_000), 1);
        assert_eq!(frame_index(1_000_000, at_25, 200_000), 5);
        assert_eq!(frame_index(1_000_000, at_25, 240_000), 6);
    }

    #[test]
    fn fractional_frame_rates_accept_only_their_quantized_boundaries() {
        let at_2997 = rate(30_000, 1_001);
        assert_eq!(frame_boundary(1_000_000, at_2997, 0), Some(0));
        assert_eq!(frame_boundary(1_000_000, at_2997, 33_366), Some(33_366));
        assert_ne!(frame_boundary(1_000_000, at_2997, 33_367), Some(33_367));
    }
}
