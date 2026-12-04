use crate::skins::{to_color32, with_alpha};
use base_plugin_core::SkinPalette;
use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2};

#[derive(Debug, Clone)]
pub struct WaveformTrackPeaks {
    pub label: String,
    pub color: [u8; 3],
    pub mins: Vec<f32>,
    pub maxs: Vec<f32>,
    pub visible: bool,
    pub dimmed: bool,
}

#[derive(Debug, Clone)]
pub struct WaveformRulerState {
    pub duration_sec: f64,
    pub zoom: f32,
    pub scroll_norm: f32,
    pub loop_start_sec: f64,
    pub loop_end_sec: f64,
    pub playhead_sec: f64,
    pub snap_enabled: bool,
    pub beats_sec: Vec<f64>,
    pub downbeats_sec: Vec<f64>,
    pub tracks: Vec<WaveformTrackPeaks>,
}

impl Default for WaveformRulerState {
    fn default() -> Self {
        Self {
            duration_sec: 0.0,
            zoom: 1.0,
            scroll_norm: 0.0,
            loop_start_sec: 0.0,
            loop_end_sec: 0.0,
            playhead_sec: 0.0,
            snap_enabled: true,
            beats_sec: Vec::new(),
            downbeats_sec: Vec::new(),
            tracks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WaveformRulerResponse {
    pub loop_changed: bool,
    pub seek_sec: Option<f64>,
    pub zoom_changed: bool,
}

#[inline]
pub fn clamp_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() {
        zoom.clamp(1.0, 32.0)
    } else {
        1.0
    }
}

pub fn snap_time_to_grid(
    time_sec: f64,
    beats_sec: &[f64],
    downbeats_sec: &[f64],
    snap_enabled: bool,
) -> f64 {
    if !snap_enabled {
        return time_sec.max(0.0);
    }
    let candidates = if !beats_sec.is_empty() {
        beats_sec
    } else if !downbeats_sec.is_empty() {
        downbeats_sec
    } else {
        return time_sec.max(0.0);
    };
    let mut best = candidates[0];
    let mut best_dist = (time_sec - best).abs();
    for &c in candidates.iter().skip(1) {
        let d = (time_sec - c).abs();
        if d < best_dist {
            best = c;
            best_dist = d;
        }
    }
    best.max(0.0)
}

pub fn shift_loop_window(
    loop_start: f64,
    loop_end: f64,
    delta_sec: f64,
    duration_sec: f64,
) -> (f64, f64) {
    let dur = duration_sec.max(0.0);
    let width = (loop_end - loop_start).max(0.05).min(dur.max(0.05));
    let mut start = (loop_start + delta_sec).max(0.0);
    if start + width > dur {
        start = (dur - width).max(0.0);
    }
    let end = (start + width).min(dur.max(start));
    (start, end)
}

pub fn draw_waveform_ruler(
    ui: &mut Ui,
    state: &mut WaveformRulerState,
    palette: SkinPalette,
    height: f32,
) -> WaveformRulerResponse {
    let mut out = WaveformRulerResponse::default();
    let total_h = height.max(96.0);
    let (full_rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), total_h), Sense::hover());

    let overview_h = 22.0;
    let overview_rect = Rect::from_min_max(
        full_rect.min,
        Pos2::new(full_rect.max.x, full_rect.min.y + overview_h),
    );
    let main_rect = Rect::from_min_max(
        Pos2::new(full_rect.min.x, overview_rect.max.y + 4.0),
        full_rect.max,
    );

    let bg_recessed = to_color32(palette.bg_recessed);
    let border = to_color32(palette.border_hairline);
    let text_muted = to_color32(palette.text_muted);
    let accent = to_color32(palette.accent_primary);

    let painter = ui.painter();
    painter.rect_filled(overview_rect, 3.0, bg_recessed);
    painter.rect_stroke(overview_rect, 3.0, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
    painter.rect_filled(main_rect, 4.0, bg_recessed);
    painter.rect_stroke(main_rect, 4.0, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);

    let dur = state.duration_sec.max(0.001);
    state.zoom = clamp_zoom(state.zoom);
    let visible_span = dur / state.zoom as f64;
    let max_scroll = (dur - visible_span).max(0.0);
    state.scroll_norm = state.scroll_norm.clamp(0.0, 1.0);
    let view_start = max_scroll * state.scroll_norm as f64;
    let view_end = (view_start + visible_span).min(dur);

    // Overview bars + zoom window indicator
    if let Some(first_track) = state.tracks.first() {
        draw_track_peaks(painter, overview_rect.shrink2(Vec2::new(2.0, 3.0)), first_track, 0.0, dur, dur, accent);
    }
    let ov_x0 = overview_rect.min.x + ((view_start / dur) as f32) * overview_rect.width();
    let ov_x1 = overview_rect.min.x + ((view_end / dur) as f32) * overview_rect.width();
    let ov_win = Rect::from_min_max(
        Pos2::new(ov_x0, overview_rect.min.y + 1.0),
        Pos2::new(ov_x1.max(ov_x0 + 8.0), overview_rect.max.y - 1.0),
    );
    painter.rect_stroke(ov_win, 2.0, Stroke::new(1.2_f32, accent), egui::StrokeKind::Inside);

    let ov_resp = ui.interact(overview_rect, ui.id().with("wf_overview"), Sense::click_and_drag());
    if (ov_resp.clicked() || ov_resp.dragged()) && max_scroll > 0.0 {
        if let Some(pos) = ov_resp.interact_pointer_pos() {
            let norm = ((pos.x - overview_rect.min.x) / overview_rect.width().max(1.0)).clamp(0.0, 1.0);
            state.scroll_norm = norm;
        }
    }

    // Bar grid lines
    let time_to_x = |t: f64| -> f32 {
        let frac = ((t - view_start) / (view_end - view_start).max(1e-6)).clamp(0.0, 1.0) as f32;
        main_rect.min.x + frac * main_rect.width()
    };
    let x_to_time = |x: f32| -> f64 {
        let frac = ((x - main_rect.min.x) / main_rect.width().max(1.0)).clamp(0.0, 1.0) as f64;
        view_start + frac * (view_end - view_start)
    };

    for (idx, &db) in state.downbeats_sec.iter().enumerate() {
        if db < view_start || db > view_end {
            continue;
        }
        let x = time_to_x(db);
        painter.line_segment(
            [Pos2::new(x, main_rect.min.y + 2.0), Pos2::new(x, main_rect.max.y - 2.0)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(148, 163, 184, 55)),
        );
        painter.text(
            Pos2::new(x + 4.0, main_rect.min.y + 4.0),
            Align2::LEFT_TOP,
            format!("Bar {}", idx + 1),
            FontId::monospace(10.5),
            text_muted,
        );
    }

    // Multi-track waveforms
    let wave_area = Rect::from_min_max(
        Pos2::new(main_rect.min.x + 2.0, main_rect.min.y + 18.0),
        Pos2::new(main_rect.max.x - 2.0, main_rect.max.y - 4.0),
    );
    let visible_tracks: Vec<&WaveformTrackPeaks> =
        state.tracks.iter().filter(|t| t.visible).collect();
    if !visible_tracks.is_empty() {
        let lane_h = wave_area.height() / visible_tracks.len() as f32;
        for (i, tr) in visible_tracks.iter().enumerate() {
            let lane_rect = Rect::from_min_max(
                Pos2::new(wave_area.min.x, wave_area.min.y + i as f32 * lane_h),
                Pos2::new(wave_area.max.x, wave_area.min.y + (i + 1) as f32 * lane_h),
            );
            let c = to_color32(tr.color);
            draw_track_peaks(painter, lane_rect, tr, view_start, view_end, dur, c);
        }
    }

    // Loop A-B shaded region & draggable handles
    let loop_x0 = time_to_x(state.loop_start_sec);
    let loop_x1 = time_to_x(state.loop_end_sec).max(loop_x0 + 4.0);
    let loop_rect = Rect::from_min_max(
        Pos2::new(loop_x0, main_rect.min.y + 16.0),
        Pos2::new(loop_x1, main_rect.max.y - 2.0),
    );
    painter.rect_filled(loop_rect, 0.0, with_alpha(palette.accent_primary, 38));
    painter.line_segment(
        [Pos2::new(loop_x0, main_rect.min.y + 16.0), Pos2::new(loop_x0, main_rect.max.y)],
        Stroke::new(2.0_f32, accent),
    );
    painter.line_segment(
        [Pos2::new(loop_x1, main_rect.min.y + 16.0), Pos2::new(loop_x1, main_rect.max.y)],
        Stroke::new(2.0_f32, accent),
    );

    // Handle pills A / B
    let handle_a = Rect::from_center_size(Pos2::new(loop_x0, main_rect.min.y + 12.0), Vec2::new(18.0, 16.0));
    let handle_b = Rect::from_center_size(Pos2::new(loop_x1, main_rect.min.y + 12.0), Vec2::new(18.0, 16.0));
    painter.rect_filled(handle_a, 3.0, accent);
    painter.rect_filled(handle_b, 3.0, accent);
    let label_fg = if palette.is_light { Color32::WHITE } else { Color32::from_rgb(9, 16, 13) };
    painter.text(handle_a.center(), Align2::CENTER_CENTER, "A", FontId::monospace(10.0), label_fg);
    painter.text(handle_b.center(), Align2::CENTER_CENTER, "B", FontId::monospace(10.0), label_fg);

    let drag_a = ui.interact(handle_a.expand(4.0), ui.id().with("wf_loop_a"), Sense::drag());
    if drag_a.dragged() {
        if let Some(pos) = drag_a.interact_pointer_pos() {
            let t = snap_time_to_grid(x_to_time(pos.x), &state.beats_sec, &state.downbeats_sec, state.snap_enabled);
            if t < state.loop_end_sec - 0.05 {
                state.loop_start_sec = t;
                out.loop_changed = true;
            }
        }
    }

    let drag_b = ui.interact(handle_b.expand(4.0), ui.id().with("wf_loop_b"), Sense::drag());
    if drag_b.dragged() {
        if let Some(pos) = drag_b.interact_pointer_pos() {
            let t = snap_time_to_grid(x_to_time(pos.x), &state.beats_sec, &state.downbeats_sec, state.snap_enabled);
            if t > state.loop_start_sec + 0.05 && t <= dur {
                state.loop_end_sec = t;
                out.loop_changed = true;
            }
        }
    }

    // Playhead
    if state.playhead_sec >= view_start && state.playhead_sec <= view_end {
        let px = time_to_x(state.playhead_sec);
        painter.line_segment(
            [Pos2::new(px, main_rect.min.y), Pos2::new(px, main_rect.max.y)],
            Stroke::new(1.5_f32, to_color32(palette.accent_secondary)),
        );
    }

    // Click to seek on main waveform + mouse wheel zoom
    let main_resp = ui.interact(main_rect, ui.id().with("wf_main"), Sense::click());
    if main_resp.clicked() {
        if let Some(pos) = main_resp.interact_pointer_pos() {
            let t = x_to_time(pos.x);
            state.playhead_sec = t;
            out.seek_sec = Some(t);
        }
    }
    if main_resp.hovered() {
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll_y.abs() > 0.5 {
            let factor = if scroll_y > 0.0 { 1.15 } else { 0.87 };
            state.zoom = clamp_zoom(state.zoom * factor);
            out.zoom_changed = true;
        }
    }

    out
}

fn draw_track_peaks(
    painter: &egui::Painter,
    rect: Rect,
    track: &WaveformTrackPeaks,
    view_start: f64,
    view_end: f64,
    total_dur: f64,
    color: Color32,
) {
    let n = track.maxs.len().min(track.mins.len());
    if n == 0 || rect.width() <= 2.0 || rect.height() <= 2.0 {
        return;
    }
    let alpha = if track.dimmed { 55 } else { 220 };
    let draw_color = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
    let mid_y = rect.center().y;
    let half_h = rect.height() * 0.46;

    let bars = (rect.width() / 2.5).floor().max(16.0) as usize;
    let step = rect.width() / bars as f32;

    for b in 0..bars {
        let t0 = view_start + (b as f64 / bars as f64) * (view_end - view_start);
        let idx = ((t0 / total_dur) * n as f64).floor() as usize;
        let idx = idx.min(n - 1);
        let peak_pos = track.maxs[idx].abs().clamp(0.0, 1.0);
        let peak_neg = track.mins[idx].abs().clamp(0.0, 1.0);
        let x = rect.min.x + b as f32 * step;
        let top = mid_y - peak_pos * half_h;
        let bot = mid_y + peak_neg * half_h;
        painter.line_segment(
            [Pos2::new(x, top), Pos2::new(x, bot.max(top + 1.0))],
            Stroke::new(step.max(1.2) * 0.72, draw_color),
        );
    }
}
