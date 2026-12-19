use super::*;
use skysurf_core::{
    AgentMode, Annotation, AnnotationColor, AnnotationKind, ClickRipple, ConfirmPrompt,
    CursorVisualState, DragTrail, HudHitAction, HudPhase, HudState, MouseButton, OverlayState,
    RectF, RiskLevel, ToolCallBadge, TrayState,
};

const ALL_PHASES: [HudPhase; 9] = [
    HudPhase::Listening,
    HudPhase::Routing,
    HudPhase::Thinking,
    HudPhase::Acting,
    HudPhase::Confirming,
    HudPhase::TextInput,
    HudPhase::Paused,
    HudPhase::Done,
    HudPhase::Error,
];

/// Writes `surface` to `<temp_dir>/skysurf-ui-test/<name>.png` when `SKYSURF_WRITE_TEST_PNGS=1`.
fn maybe_save_png(surface: &RenderedSurface, name: &str) {
    if std::env::var("SKYSURF_WRITE_TEST_PNGS").ok().as_deref() != Some("1") {
        return;
    }
    let dir = std::env::temp_dir().join("skysurf-ui-test");
    surface
        .save_png(&dir.join(format!("{name}.png")))
        .expect("failed to save test PNG");
    // Also write an opaque preview composited over a desktop-like gradient, so translucency,
    // shadows, and glows can be judged in any image viewer.
    preview_on_desktop(surface)
        .save_png(&dir.join("preview").join(format!("{name}.png")))
        .expect("failed to save preview PNG");
}

/// Composites a premultiplied BGRA surface over an opaque blue-gray "wallpaper" gradient.
fn preview_on_desktop(surface: &RenderedSurface) -> RenderedSurface {
    let (w, h) = (surface.width as usize, surface.height as usize);
    let mut out = RenderedSurface::empty(surface.width, surface.height);
    for y in 0..h {
        for x in 0..w {
            let t = (x as f32 / w.max(1) as f32) * 0.5 + (y as f32 / h.max(1) as f32) * 0.5;
            // Left half slightly lighter, like a bright app window behind the overlay.
            let (r0, g0, b0) = if x < w / 2 {
                (214.0, 222.0, 232.0)
            } else {
                (96.0, 118.0, 148.0)
            };
            let bg = [b0 - 30.0 * t, g0 - 30.0 * t, r0 - 30.0 * t];
            let i = (y * w + x) * 4;
            let s = &surface.bgra[i..i + 4];
            let inv = 1.0 - s[3] as f32 / 255.0;
            for c in 0..3 {
                out.bgra[i + c] = (s[c] as f32 + bg[c] * inv).round().clamp(0.0, 255.0) as u8;
            }
            out.bgra[i + 3] = 255;
        }
    }
    out
}

fn sample_state(phase: HudPhase) -> HudState {
    let mut st = HudState {
        phase,
        tick_ms: 1234,
        task_elapsed_ms: 120,
        step: 2,
        max_steps: 16,
        audio_levels: (0..12)
            .map(|i| ((i as f32 * 0.7).sin() * 0.5 + 0.5).clamp(0.0, 1.0))
            .collect(),
        ..HudState::default()
    };
    match phase {
        HudPhase::Listening => st.headline = "open settings and turn on dark mode".into(),
        HudPhase::Routing => {
            st.headline = "Routing".into();
            st.subtitle = Some("SubQ Snap · 94ms".into());
        }
        HudPhase::Thinking => {
            st.headline = "Planning the next step".into();
            st.subtitle = Some("Step 2/16 · DeepSeek V4.1 Flash".into());
            st.task_elapsed_ms = 2400;
        }
        HudPhase::Acting => {
            st.active_tool = Some(ToolCallBadge {
                icon: "cursor".into(),
                label: "Clicking \"Settings\"".into(),
                tier: "DeepSeek V4.1 Flash".into(),
                elapsed_ms: Some(84),
                ok: None,
            });
        }
        HudPhase::Confirming => {
            st.confirm = Some(ConfirmPrompt {
                id: "c1".into(),
                prompt_id: 7,
                summary: "Run `Remove-Item -Recurse C:\\Temp\\build`".into(),
                reason: "Deletes files on disk. This cannot be undone.".into(),
                risk: RiskLevel::High,
            });
        }
        HudPhase::TextInput => st.text_input = "summarize my quarterly report".into(),
        HudPhase::Paused => st.subtitle = Some("Move the mouse back or press Resume".into()),
        HudPhase::Done => st.headline = "Dark mode is now on in Windows Settings.".into(),
        HudPhase::Error => st.headline = "Couldn't find the \"Settings\" window.".into(),
        HudPhase::Hidden => {}
    }
    st
}

fn rects_overlap(a: &RectF, b: &RectF) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn assert_hud_ok(out: &HudRenderOutput, label: &str) {
    let surf = &out.surface;
    assert_eq!(
        surf.bgra.len(),
        (surf.width * surf.height * 4) as usize,
        "{label}: buffer size"
    );
    assert!(
        surf.count_visible_pixels() > 1000,
        "{label}: HUD should have visible pixels"
    );
    assert!(out.logical_width > 0 && out.logical_height > 0);
    for hr in &out.hit_regions {
        let r = hr.rect;
        assert!(
            r.width > 0.0 && r.height > 0.0,
            "{label}: empty hit region {:?}",
            hr
        );
        assert!(
            r.x >= 0.0 && r.y >= 0.0,
            "{label}: hit region out of bounds {:?}",
            hr
        );
        assert!(
            r.x + r.width <= surf.width as f32 + 0.01
                && r.y + r.height <= surf.height as f32 + 0.01,
            "{label}: hit region {:?} exceeds surface {}x{}",
            hr,
            surf.width,
            surf.height
        );
    }
    for (i, a) in out.hit_regions.iter().enumerate() {
        for b in out.hit_regions.iter().skip(i + 1) {
            assert!(
                !rects_overlap(&a.rect, &b.rect),
                "{label}: overlapping hit regions {:?} / {:?}",
                a,
                b
            );
        }
    }
    // Premultiplied invariant: color channels never exceed alpha.
    for px in surf.bgra.chunks_exact(4) {
        assert!(
            px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
            "{label}: not premultiplied"
        );
    }
}

fn actions(out: &HudRenderOutput) -> Vec<HudHitAction> {
    out.hit_regions.iter().map(|h| h.action).collect()
}

#[test]
fn renderer_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SkysurfRenderer>();
    assert_send_sync::<RenderedSurface>();
    assert_send_sync::<HudRenderOutput>();
}

#[test]
fn renders_every_hud_phase_at_multiple_dpi_scales() {
    let r = SkysurfRenderer::new();
    for dpi in [1.0f32, 1.25, 1.5, 2.0] {
        for phase in ALL_PHASES {
            let out = r.render_hud_pill(&sample_state(phase), dpi);
            let label = format!("{phase:?}@{dpi}");
            assert_hud_ok(&out, &label);
            let expected_w = (out.logical_width as f32 * dpi).ceil() as i64;
            assert!(
                (out.surface.width as i64 - expected_w).abs() <= 2,
                "{label}: logical/physical width mismatch"
            );
            if dpi == 1.0 || dpi == 2.0 {
                maybe_save_png(
                    &out.surface,
                    &format!("hud_{phase:?}_{}x", dpi)
                        .to_lowercase()
                        .replace('.', "_"),
                );
            }
        }
    }
}

#[test]
fn hud_hit_actions_match_phase() {
    use HudHitAction::*;
    let r = SkysurfRenderer::new();
    let a = |p| actions(&r.render_hud_pill(&sample_state(p), 1.0));
    // Normal composer: field + mic + primary circle (× when idle, ■ while busy, ↑ with text).
    assert_eq!(
        a(HudPhase::Listening),
        vec![OpenTextInput, ToggleMicMute, Dismiss]
    );
    for busy in [HudPhase::Routing, HudPhase::Thinking, HudPhase::Acting] {
        assert_eq!(
            a(busy),
            vec![OpenTextInput, ToggleMicMute, Stop],
            "{busy:?}"
        );
    }
    assert_eq!(
        a(HudPhase::TextInput),
        vec![OpenTextInput, ToggleMicMute, SubmitTextInput]
    );
    assert_eq!(
        a(HudPhase::Done),
        vec![OpenTextInput, ToggleMicMute, Dismiss]
    );
    assert_eq!(
        a(HudPhase::Error),
        vec![OpenTextInput, ToggleMicMute, Dismiss]
    );
    assert_eq!(
        a(HudPhase::Paused),
        vec![OpenTextInput, PauseOrResume, Stop]
    );
    // Safety checkpoint: only the two decisions are clickable and carry the prompt ID.
    assert_eq!(
        a(HudPhase::Confirming),
        vec![DenyConfirm(7), AllowConfirm(7)]
    );

    // Confirmation text stays visible even if the user had a draft or text focus active.
    let mut conf_with_draft = sample_state(HudPhase::Confirming);
    conf_with_draft.text_input = "draft text".into();
    conf_with_draft.text_focused = true;
    let conf_plain = sample_state(HudPhase::Confirming);
    assert_eq!(
        r.render_hud_pill(&conf_with_draft, 1.0).surface.bgra,
        r.render_hud_pill(&conf_plain, 1.0).surface.bgra,
        "confirmation summary must take priority over draft text or text focus"
    );

    // Typing while busy swaps Stop for the white Send button.
    let mut st = sample_state(HudPhase::Thinking);
    st.text_input = "also open notepad".into();
    st.text_focused = true;
    assert_eq!(
        actions(&r.render_hud_pill(&st, 1.0)),
        vec![OpenTextInput, ToggleMicMute, SubmitTextInput]
    );
    // Empty focused composer has nothing to send: × closes it.
    let mut st = sample_state(HudPhase::TextInput);
    st.text_input.clear();
    assert_eq!(
        actions(&r.render_hud_pill(&st, 1.0)),
        vec![OpenTextInput, ToggleMicMute, Dismiss]
    );
}

#[test]
fn composer_field_hit_region_spans_the_bar() {
    let r = SkysurfRenderer::new();
    for dpi in [1.0f32, 1.5, 2.0] {
        let out = r.render_hud_pill(&sample_state(HudPhase::Listening), dpi);
        let field = out
            .hit_regions
            .iter()
            .find(|h| h.action == HudHitAction::OpenTextInput)
            .expect("composer field hit region");
        let mic = out
            .hit_regions
            .iter()
            .find(|h| h.action == HudHitAction::ToggleMicMute)
            .expect("mic hit region");
        let pill_w = (out.logical_width as f32 - 2.0 * HUD_SHADOW_MARGIN) * dpi;
        let pill_h = (out.logical_height as f32 - 2.0 * HUD_SHADOW_MARGIN) * dpi;
        assert!(
            field.rect.width > pill_w * 0.75,
            "field should cover most of the bar"
        );
        assert!(
            (field.rect.height - pill_h).abs() < 1.5,
            "full-height field"
        );
        assert!(field.rect.x + field.rect.width <= mic.rect.x);
        // Circular controls are ~30px wide.
        assert!((mic.rect.width - 30.0 * dpi).abs() < 1.5);
    }
}

#[test]
fn status_placeholder_shimmers_and_disappears_when_typing() {
    let r = SkysurfRenderer::new();
    let mut st = sample_state(HudPhase::Thinking);
    let a = r.render_hud_pill(&st, 1.0);
    st.tick_ms += 400;
    let b = r.render_hud_pill(&st, 1.0);
    assert_ne!(a.surface.bgra, b.surface.bgra, "status text should shimmer");
    st.tick_ms = 0;
    maybe_save_png(&r.render_hud_pill(&st, 1.0).surface, "hud_shimmer_t0");
    st.tick_ms = 850;
    maybe_save_png(&r.render_hud_pill(&st, 2.0).surface, "hud_shimmer_t850_2x");

    // Typed text replaces the status: changing the status no longer changes the field.
    st.text_input = "open notepad".into();
    let typed_a = r.render_hud_pill(&st, 1.0);
    st.headline = "Something completely different".into();
    let typed_b = r.render_hud_pill(&st, 1.0);
    assert_eq!(typed_a.surface.bgra, typed_b.surface.bgra);
    maybe_save_png(&typed_a.surface, "hud_typing_while_busy");

    // Listening with no transcript shimmers "Listening..." too.
    let mut ls = sample_state(HudPhase::Listening);
    ls.headline.clear();
    ls.audio_levels = vec![0.05; 12];
    let l0 = r.render_hud_pill(&ls, 1.0);
    ls.tick_ms += 500;
    let l1 = r.render_hud_pill(&ls, 1.0);
    assert_ne!(l0.surface.bgra, l1.surface.bgra);
    maybe_save_png(&l0.surface, "hud_listening_idle");
}

#[test]
fn mic_mute_changes_only_the_bar_visuals() {
    let r = SkysurfRenderer::new();
    let st = sample_state(HudPhase::Listening);
    let mut muted = st.clone();
    muted.mic_muted = true;
    let on = r.render_hud_pill(&st, 1.0);
    let off = r.render_hud_pill(&muted, 1.0);
    assert_ne!(on.surface.bgra, off.surface.bgra);
    assert_eq!(actions(&on), actions(&off));
    assert_eq!(on.logical_width, off.logical_width);
    maybe_save_png(&off.surface, "hud_listening_muted");
    maybe_save_png(
        &r.render_hud_pill(&muted, 2.0).surface,
        "hud_listening_muted_2x",
    );
}

#[test]
fn one_capsule_size_for_every_phase() {
    let r = SkysurfRenderer::new();
    for phase in ALL_PHASES {
        let out = r.render_hud_pill(&sample_state(phase), 1.0);
        let pill_h = out.logical_height as f32 - 2.0 * HUD_SHADOW_MARGIN;
        let pill_w = out.logical_width as f32 - 2.0 * HUD_SHADOW_MARGIN;
        assert_eq!(pill_h, HUD_HEIGHT, "{phase:?}");
        if phase == HudPhase::Confirming {
            assert!((460.0..=680.0).contains(&pill_w), "confirm width {pill_w}");
        } else {
            assert_eq!(pill_w, 460.0, "{phase:?}");
        }
    }
    assert_eq!(HUD_HEIGHT, 46.0);
    assert_eq!(HUD_CONFIRM_HEIGHT, HUD_HEIGHT);
}

#[test]
fn hud_is_monochrome() {
    // No saturated accent colors anywhere on the capsule (premultiplied channel spread stays low).
    let r = SkysurfRenderer::new();
    for phase in ALL_PHASES {
        let out = r.render_hud_pill(&sample_state(phase), 1.0);
        for px in out.surface.bgra.chunks_exact(4) {
            let (mx, mn) = (px[0].max(px[1]).max(px[2]), px[0].min(px[1]).min(px[2]));
            assert!(mx - mn <= 24, "{phase:?}: colored pixel {px:?}");
        }
    }
}

#[test]
fn cached_glass_background_is_pixel_identical() {
    let warm = SkysurfRenderer::new();
    for phase in ALL_PHASES {
        let st = sample_state(phase);
        let first = warm.render_hud_pill(&st, 1.25);
        let second = warm.render_hud_pill(&st, 1.25); // served from the background cache
        let fresh = SkysurfRenderer::new().render_hud_pill(&st, 1.25);
        assert_eq!(
            first.surface.bgra, second.surface.bgra,
            "{phase:?}: cache changed output"
        );
        assert_eq!(
            first.surface.bgra, fresh.surface.bgra,
            "{phase:?}: renderer instances differ"
        );
    }
}

#[test]
fn hud_edge_cases_do_not_overflow_or_panic() {
    let r = SkysurfRenderer::new();
    // Hidden -> tiny transparent surface.
    let hidden = r.render_hud_pill(&HudState::default(), 1.0);
    assert!(hidden.hit_regions.is_empty());
    assert_eq!(hidden.surface.count_visible_pixels(), 0);

    let long = "an extremely long headline that should be truncated with an ellipsis well before it collides with any of the buttons on the right side of the pill ".repeat(4);
    for phase in ALL_PHASES {
        let mut st = sample_state(phase);
        st.headline = long.clone();
        st.subtitle = Some(long.clone());
        st.text_input = long.clone();
        if let Some(t) = st.active_tool.as_mut() {
            t.label = long.clone();
        }
        if let Some(c) = st.confirm.as_mut() {
            c.summary = long.clone();
            c.reason = long.clone();
        }
        st.audio_levels = vec![f32::NAN, 5.0, -1.0];
        st.mode = AgentMode::DryRun;
        st.text_focused = true;
        let out = r.render_hud_pill(&st, 1.0);
        assert_hud_ok(&out, &format!("long {phase:?}"));
        assert!(
            out.logical_width <= 700,
            "{phase:?}: pill must stay bounded ({}px)",
            out.logical_width
        );
        maybe_save_png(&out.surface, &format!("hud_long_{phase:?}").to_lowercase());

        // Empty strings / no audio.
        let mut empty = sample_state(phase);
        empty.headline.clear();
        empty.subtitle = None;
        empty.text_input.clear();
        empty.audio_levels.clear();
        empty.active_tool = None;
        empty.confirm = None;
        assert_hud_ok(&r.render_hud_pill(&empty, 1.0), &format!("empty {phase:?}"));
    }
    // Absurd DPI values are clamped.
    assert_hud_ok(
        &r.render_hud_pill(&sample_state(HudPhase::Done), f32::NAN),
        "nan dpi",
    );
    assert_hud_ok(
        &r.render_hud_pill(&sample_state(HudPhase::Done), 0.0),
        "zero dpi",
    );
}

#[test]
fn text_input_placeholder_and_caret() {
    let r = SkysurfRenderer::new();
    let mut st = sample_state(HudPhase::TextInput);
    st.text_input.clear();
    let on = r.render_hud_pill(&st, 1.0);
    maybe_save_png(&on.surface, "hud_textinput_placeholder");
    st.tick_ms = 530; // caret hidden phase
    let off = r.render_hud_pill(&st, 1.0);
    assert_ne!(on.surface.bgra, off.surface.bgra, "caret should blink");

    // `text_focused` outside the TextInput phase also shows the placeholder (no status).
    let mut focused = sample_state(HudPhase::Acting);
    focused.text_focused = true;
    focused.tick_ms = 1234;
    let a = r.render_hud_pill(&focused, 1.0);
    focused.tick_ms = 1234 + 2 * 1700; // same caret & shimmer phase
    focused.active_tool = None;
    let b = r.render_hud_pill(&focused, 1.0);
    assert_eq!(
        a.surface.bgra, b.surface.bgra,
        "status must be hidden while focused"
    );
    maybe_save_png(&a.surface, "hud_focused_placeholder_busy");

    // Long typed text scrolls so its tail stays visible.
    let mut long = sample_state(HudPhase::TextInput);
    long.text_input =
        "please open the quarterly report in excel and then summarize the revenue".into();
    maybe_save_png(&r.render_hud_pill(&long, 2.0).surface, "hud_typing_long_2x");
}

fn ann(
    kind: AnnotationKind,
    x: f32,
    y: f32,
    label: &str,
    color: AnnotationColor,
    now: u64,
) -> Annotation {
    Annotation {
        id: format!("{kind:?}"),
        kind,
        x,
        y,
        width: 120.0,
        height: 60.0,
        to_x: None,
        to_y: None,
        label: Some(label.to_string()),
        color,
        duration_ms: 8000,
        created_at_ms: now - 1000,
    }
}

fn sample_overlay(now: u64) -> OverlayState {
    let mut arrow = ann(
        AnnotationKind::Arrow,
        560.0,
        640.0,
        "Then click here",
        AnnotationColor::Amber,
        now,
    );
    arrow.to_x = Some(700.0);
    arrow.to_y = Some(520.0);
    let mut circle = ann(
        AnnotationKind::Circle,
        880.0,
        160.0,
        "Toggle",
        AnnotationColor::Emerald,
        now,
    );
    circle.width = 30.0;
    let mut spot = ann(
        AnnotationKind::Spotlight,
        250.0,
        700.0,
        "Display settings",
        AnnotationColor::Cyan,
        now,
    );
    spot.width = 180.0;
    spot.height = 120.0;
    spot.duration_ms = 0; // sticky
    OverlayState {
        cursor: CursorVisualState {
            visible: true,
            from_x: 300.0,
            from_y: 300.0,
            target_x: 480.0,
            target_y: 420.0,
            move_started_ms: now - 50,
            move_duration_ms: 170,
            action_tag: Some("Clicking \"Settings\"".into()),
            ..CursorVisualState::default()
        },
        ripples: vec![
            ClickRipple {
                x: 480.0,
                y: 420.0,
                button: MouseButton::Left,
                double_click: true,
                created_at_ms: now - 120,
                duration_ms: 600,
            },
            ClickRipple {
                x: 620.0,
                y: 300.0,
                button: MouseButton::Right,
                double_click: false,
                created_at_ms: now - 200,
                duration_ms: 600,
            },
        ],
        drag_trails: vec![DragTrail {
            from_x: 100.0,
            from_y: 900.0,
            to_x: 400.0,
            to_y: 880.0,
            created_at_ms: now - 100,
            duration_ms: 900,
        }],
        annotations: vec![
            ann(
                AnnotationKind::HighlightBox,
                300.0,
                200.0,
                "Settings button",
                AnnotationColor::Cyan,
                now,
            ),
            circle,
            arrow,
            ann(
                AnnotationKind::Callout,
                780.0,
                760.0,
                "Step 1: Toggle dark theme here.\nStep 2: Every app updates immediately.",
                AnnotationColor::White,
                now,
            ),
            spot,
        ],
        tick_ms: now,
    }
}

#[test]
fn renders_full_overlay() {
    let r = SkysurfRenderer::new();
    let now = 1_700_000_000_000u64;
    let overlay = sample_overlay(now);
    for (w, h, dpi) in [(1920u32, 1080u32, 1.0f32), (2560, 1440, 1.5)] {
        let surf = r.render_overlay_canvas(&overlay, w, h, dpi);
        assert_eq!((surf.width, surf.height), (w, h));
        assert_eq!(surf.bgra.len(), (w * h * 4) as usize);
        // Spotlight scrim covers most of the screen.
        assert!(surf.count_visible_pixels() > (w * h) as usize / 2);
        maybe_save_png(&surf, &format!("overlay_{w}x{h}"));
    }
    // Each annotation alone produces visible pixels.
    for a in &overlay.annotations {
        let single = OverlayState {
            annotations: vec![a.clone()],
            tick_ms: now,
            ..OverlayState::default()
        };
        let surf = r.render_overlay_canvas(&single, 1280, 720, 1.0);
        assert!(
            surf.count_visible_pixels() > 200,
            "{:?} should draw",
            a.kind
        );
        maybe_save_png(&surf, &format!("overlay_only_{:?}", a.kind).to_lowercase());
    }
    // Cursor alone, including tag clamping at the bottom-right corner.
    let mut corner = OverlayState {
        tick_ms: now,
        ..OverlayState::default()
    };
    corner.cursor = CursorVisualState {
        visible: true,
        from_x: 995.0,
        from_y: 995.0,
        target_x: 995.0,
        target_y: 995.0,
        action_tag: Some("Typing \"quarterly report\"".into()),
        ..CursorVisualState::default()
    };
    let surf = r.render_overlay_canvas(&corner, 1280, 720, 1.0);
    assert!(surf.count_visible_pixels() > 300);
    maybe_save_png(&surf, "overlay_cursor_corner");
}

#[test]
fn overlay_nothing_active_is_transparent() {
    let r = SkysurfRenderer::new();
    let surf = r.render_overlay_canvas(&OverlayState::default(), 640, 360, 1.0);
    assert_eq!(surf.count_visible_pixels(), 0);
    let zero = r.render_overlay_canvas(&OverlayState::default(), 0, 0, 1.0);
    assert!(zero.bgra.is_empty());
}

#[test]
fn overlay_active_visuals_expire() {
    let now = 10_000u64;
    let mut ov = sample_overlay(now);
    assert!(SkysurfRenderer::overlay_has_active_visuals(&ov, now));
    ov.cursor.visible = false;
    // Sticky spotlight keeps the overlay alive forever.
    assert!(SkysurfRenderer::overlay_has_active_visuals(
        &ov,
        now + 1_000_000
    ));
    ov.annotations.retain(|a| a.duration_ms != 0);
    assert!(SkysurfRenderer::overlay_has_active_visuals(&ov, now));
    // Annotations were created at now-1000 with 8000ms lifetime -> expire at now+7000.
    assert!(SkysurfRenderer::overlay_has_active_visuals(&ov, now + 6999));
    assert!(!SkysurfRenderer::overlay_has_active_visuals(
        &ov,
        now + 7000
    ));

    // Ripples / trails alone.
    let ripple_only = OverlayState {
        ripples: ov.ripples.clone(),
        ..OverlayState::default()
    };
    assert!(SkysurfRenderer::overlay_has_active_visuals(
        &ripple_only,
        now
    ));
    assert!(!SkysurfRenderer::overlay_has_active_visuals(
        &ripple_only,
        now + 600
    ));
    let trail_only = OverlayState {
        drag_trails: ov.drag_trails.clone(),
        ..OverlayState::default()
    };
    assert!(SkysurfRenderer::overlay_has_active_visuals(
        &trail_only,
        now
    ));
    assert!(!SkysurfRenderer::overlay_has_active_visuals(
        &trail_only,
        now + 800
    ));
    assert!(!SkysurfRenderer::overlay_has_active_visuals(
        &OverlayState::default(),
        now
    ));

    // An expired overlay renders nothing.
    let r = SkysurfRenderer::new();
    let mut expired = ov.clone();
    expired.tick_ms = now + 7000;
    assert_eq!(
        r.render_overlay_canvas(&expired, 800, 600, 1.0)
            .count_visible_pixels(),
        0
    );
}

#[test]
fn annotation_fades_in_and_out() {
    let mut a = Annotation::new(AnnotationKind::HighlightBox, 500.0, 500.0);
    a.created_at_ms = 1000;
    a.duration_ms = 2000;
    assert_eq!(annotation_opacity(&a, 1000), Some(0.0));
    assert!((annotation_opacity(&a, 1090).unwrap() - 0.5).abs() < 0.01);
    assert_eq!(annotation_opacity(&a, 1500), Some(1.0));
    let near_end = annotation_opacity(&a, 2825).unwrap();
    assert!(near_end > 0.0 && near_end < 0.6, "{near_end}");
    assert_eq!(annotation_opacity(&a, 3000), None);
    a.duration_ms = 0;
    assert_eq!(annotation_opacity(&a, 1_000_000), Some(1.0));
}

#[test]
fn cursor_interpolation_eases_out() {
    let c = CursorVisualState {
        from_x: 0.0,
        from_y: 0.0,
        target_x: 1000.0,
        target_y: 500.0,
        move_started_ms: 100,
        move_duration_ms: 200,
        ..CursorVisualState::default()
    };
    assert_eq!(interpolate_cursor(&c, 50), (0.0, 0.0));
    assert_eq!(interpolate_cursor(&c, 100), (0.0, 0.0));
    let (x, y) = interpolate_cursor(&c, 200);
    assert!(
        (x - 875.0).abs() < 0.01 && (y - 437.5).abs() < 0.01,
        "({x}, {y})"
    );
    assert_eq!(interpolate_cursor(&c, 300), (1000.0, 500.0));
    assert_eq!(interpolate_cursor(&c, 10_000), (1000.0, 500.0));
    let instant = CursorVisualState {
        move_duration_ms: 0,
        ..c.clone()
    };
    assert_eq!(interpolate_cursor(&instant, 0), (1000.0, 500.0));
}

#[test]
fn renders_all_tray_states() {
    let r = SkysurfRenderer::new();
    let states = [
        TrayState::Idle,
        TrayState::Listening,
        TrayState::Acting,
        TrayState::Confirming,
        TrayState::Error,
    ];
    let mut buffers = Vec::new();
    for state in states {
        for size in [16u32, 20, 24, 32, 48, 64] {
            let s = r.render_tray_icon(state, size);
            assert_eq!((s.width, s.height), (size, size));
            assert_eq!(s.bgra.len(), (size * size * 4) as usize);
            assert!(
                s.count_visible_pixels() as u32 > size * size / 2,
                "{state:?}@{size}"
            );
            if size == 32 || size == 64 {
                maybe_save_png(&s, &format!("tray_{state:?}_{size}").to_lowercase());
            }
        }
        buffers.push(r.render_tray_icon(state, 32).bgra);
    }
    for i in 0..buffers.len() {
        for j in i + 1..buffers.len() {
            assert_ne!(buffers[i], buffers[j], "tray states must look distinct");
        }
    }
}

#[test]
fn surface_pixel_conversions() {
    // Premultiplied BGRA half-transparent pure red: R=128 premultiplied, A=128.
    let s = RenderedSurface {
        width: 2,
        height: 1,
        bgra: vec![0, 0, 128, 128, 10, 20, 30, 255],
    };
    let rgba = s.to_rgba_straight();
    assert_eq!(&rgba[0..4], &[255, 0, 0, 128]);
    assert_eq!(&rgba[4..8], &[30, 20, 10, 255]);
    let e = RenderedSurface::empty(3, 2);
    assert_eq!(e.bgra.len(), 24);
    assert!(e.to_rgba_straight().iter().all(|&b| b == 0));
    assert!(RenderedSurface::empty(0, 0)
        .save_png(std::path::Path::new("/tmp/never.png"))
        .is_err());
}

#[test]
fn rgba_to_bgra_swap_matches_tiny_skia() {
    let r = SkysurfRenderer::new();
    let tray = r.render_tray_icon(TrayState::Idle, 32);
    // Idle badge is a cool dark slate: blue channel (index 0 in BGRA) must exceed red (index 2).
    let center = ((27 * 32 + 7) * 4) as usize; // lower-left badge area, clear of the emblem
    let px = &tray.bgra[center..center + 4];
    assert!(
        px[3] > 200 && px[0] > px[2],
        "expected blue-dominant BGRA pixel, got {px:?}"
    );
}

#[test]
fn text_engine_measures_truncates_and_caches() {
    let r = SkysurfRenderer::new();
    let t = &r.text;
    let w = t.measure(text::FontKind::Regular, 14.0, "Hello Skysurf");
    assert!(w > 40.0 && w < 200.0, "{w}");
    let cut = t.ellipsize(
        text::FontKind::Bold,
        14.0,
        "The quick brown fox jumps over the lazy dog",
        100.0,
    );
    assert!(cut.ends_with(text::ELLIPSIS));
    assert!(t.measure(text::FontKind::Bold, 14.0, &cut) <= 100.0 + 0.5);
    let tail = t.ellipsize_start(
        text::FontKind::Regular,
        14.0,
        "The quick brown fox jumps over the lazy dog",
        100.0,
    );
    assert!(tail.starts_with(text::ELLIPSIS) && tail.ends_with("dog"));
    let lines = t.wrap(
        text::FontKind::Regular,
        13.0,
        "one two three four five six seven eight nine ten",
        80.0,
        3,
    );
    assert!(lines.len() <= 3 && !lines.is_empty());
    for l in &lines {
        assert!(t.measure(text::FontKind::Regular, 13.0, l) <= 80.5, "{l}");
    }
    // Explicit newline breaks are preserved for multi-line on-screen callouts.
    let multi = t.wrap(
        text::FontKind::Regular,
        13.0,
        "First point\nSecond point\nThird point",
        400.0,
        8,
    );
    assert_eq!(multi, vec!["First point", "Second point", "Third point"]);
    let clamped_multi = t.wrap(
        text::FontKind::Regular,
        13.0,
        "Line one\nLine two\nLine three",
        400.0,
        2,
    );
    assert_eq!(clamped_multi.len(), 2);
    assert_eq!(clamped_multi[0], "Line one");
    assert!(clamped_multi[1].starts_with("Line two"));
    let before = r.cached_glyph_count();
    let _ = t.measure(text::FontKind::Regular, 14.0, "Hello Skysurf");
    assert_eq!(
        before,
        r.cached_glyph_count(),
        "second measure must hit the cache"
    );
    // Glyphs used by the HUD exist in some embedded font (no tofu): …, —, ↵, ·
    for ch in ['…', '—', '↵', '·', '"', '✓'] {
        assert!(t.can_render(ch), "no glyph for {ch:?}");
        let g = t.glyph(text::FontKind::Bold, 14.0, ch);
        assert!(
            g.metrics.advance_width > 0.0 && !g.coverage.is_empty(),
            "missing glyph {ch}"
        );
    }
    // Preserve intentional blank lines between non-empty paragraphs.
    let blank = t.wrap(text::FontKind::Regular, 13.0, "First\n\nSecond", 400.0, 5);
    assert_eq!(blank, vec!["First", "", "Second"]);
    // ellipsize_start returns empty when even the ellipsis exceeds max_w.
    assert_eq!(
        t.ellipsize_start(text::FontKind::Regular, 14.0, "……", 1.0),
        ""
    );
    // Unmapped non-whitespace codepoints (e.g. CJK/emoji) render a visible replacement glyph, not blank space.
    for ch in ['中', '文', '🚀'] {
        let g = t.glyph(text::FontKind::Regular, 14.0, ch);
        assert!(
            g.coverage.iter().any(|&c| c > 0),
            "unmapped glyph {ch:?} should render visibly"
        );
    }

    // Kerning in ellipsize_middle and ellipsize_start must never exceed max_w.
    let kern_sample = format!(
        "Confirm: Run powershell: {}{}",
        "x".repeat(100),
        "r\u{2019}".repeat(80)
    );
    let mid = t.ellipsize_middle(crate::text::FontKind::Regular, 14.0, &kern_sample, 100.0);
    assert!(
        t.measure(crate::text::FontKind::Regular, 14.0, &mid) <= 100.0 + 1e-3,
        "ellipsize_middle exceeded max_w: {}",
        t.measure(crate::text::FontKind::Regular, 14.0, &mid)
    );
    let start = t.ellipsize_start(crate::text::FontKind::Regular, 14.0, &kern_sample, 100.0);
    assert!(
        t.measure(crate::text::FontKind::Regular, 14.0, &start) <= 100.0 + 1e-3,
        "ellipsize_start exceeded max_w: {}",
        t.measure(crate::text::FontKind::Regular, 14.0, &start)
    );
}

#[test]
fn confirmation_wraps_and_respects_monitor_width_bound() {
    let r = SkysurfRenderer::new();
    let mut st = sample_state(HudPhase::Confirming);
    if let Some(c) = &mut st.confirm {
        c.summary = "Run powershell: Remove-Item -Recurse -Force \"C:\\Users\\demo\\Documents\\VeryLongArchiveDirectory\\Nested\\target-file.zip\" -Confirm:$false".into();
    }
    // Simulate a 1080px-wide monitor at 200% DPI (540 logical px, leaving 516 logical px max).
    let out = r.render_hud_pill_in_bounds(&st, 2.0, 516.0);
    assert!(
        out.logical_width <= 516,
        "confirm HUD logical width {} must fit within 516",
        out.logical_width
    );
    assert!(
        out.logical_height > (HUD_HEIGHT + HUD_SHADOW_MARGIN * 2.0) as u32,
        "long confirmation should expand vertically instead of truncating arguments"
    );
    for hr in &out.hit_regions {
        assert!(
            hr.rect.x + hr.rect.width <= out.surface.width as f32 + 1.0,
            "control hit region {:?} must stay inside rendered surface",
            hr.action
        );
    }

    // Long confirmation constrained by monitor height must cap card height, expose scroll range,
    // and keep Cancel/Allow hit regions inside the rendered surface.
    let mut tall = sample_state(HudPhase::Confirming);
    if let Some(c) = &mut tall.confirm {
        c.summary = (0..40)
            .map(|i| format!("arg{i}=\"C:\\Users\\demo\\report  final_{i}.txt\""))
            .collect::<Vec<_>>()
            .join(" ");
    }
    let out_top = r.render_hud_pill_with_bounds(&tall, 1.5, 520.0, 220.0, 0);
    assert!(
        out_top.logical_height <= 220,
        "confirm HUD height {} must fit within 220",
        out_top.logical_height
    );
    assert!(
        out_top.max_confirm_scroll > 0,
        "overflowing confirmation must report positive max_confirm_scroll"
    );
    let out_scrolled =
        r.render_hud_pill_with_bounds(&tall, 1.5, 520.0, 220.0, out_top.max_confirm_scroll);
    assert_ne!(
        out_top.surface.bgra, out_scrolled.surface.bgra,
        "scrolling confirmation must reveal later lines"
    );
    for hr in &out_scrolled.hit_regions {
        assert!(
            hr.rect.y + hr.rect.height <= out_scrolled.surface.height as f32 + 1.0,
            "button hit region {:?} must remain visible within capped height",
            hr.action
        );
    }

    assert!(out_top.confirm_fits_height);

    // A height limit below the minimum confirmation layout is reported as an explicit no-fit
    // (the minimum layout is still rendered as a fallback, matching the previous behavior).
    let no_fit = r.render_hud_pill_with_bounds(&tall, 1.5, 520.0, 60.0, 0);
    assert!(!no_fit.confirm_fits_height);
    assert!(no_fit.logical_height > 60);
    assert!(r.render_hud_pill(&tall, 1.5).confirm_fits_height);
    // A finite zero bound is an explicit limit (not "unconstrained") for wrapped AND short prompts.
    assert!(
        !r.render_hud_pill_with_bounds(&tall, 1.5, 520.0, 0.0, 0)
            .confirm_fits_height
    );
    let short = sample_state(HudPhase::Confirming);
    assert!(
        !r.render_hud_pill_with_bounds(&short, 1.5, 1600.0, 0.0, 0)
            .confirm_fits_height
    );
    assert!(
        r.render_hud_pill_with_bounds(&short, 1.5, 1600.0, f32::NAN, 0)
            .confirm_fits_height
    );

    // Whitespace preservation in wrap_untruncated: double spaces stay intact on same row and
    // render explicitly as whitespace markers across a wrap boundary, distinct from literal `·`.
    let te = crate::text::TextEngine::new();
    let single = te.wrap_untruncated(
        crate::text::FontKind::Regular,
        14.0,
        "report  final.txt",
        400.0,
    );
    assert_eq!(single, vec!["report  final.txt"]);
    let wrapped = te.wrap_untruncated(
        crate::text::FontKind::Regular,
        14.0,
        "report  final.txt",
        70.0,
    );
    assert!(wrapped.len() >= 2, "expected wrap: {wrapped:?}");
    let joined = wrapped.join("");
    let marker_pair: String = [crate::text::WS_MARKER; 2].iter().collect();
    assert!(
        joined.contains(&marker_pair),
        "wrapped double space must stay explicitly visible: {wrapped:?}"
    );
    assert!(te.can_render(crate::text::WS_MARKER));
    // Literal `·` stays literal and literal marker codepoints are reversibly escaped, so a
    // rendered marker always means a real space and literal U+E000 / U+E001 / U+FFFD all differ.
    let literal = te.wrap_untruncated(
        crate::text::FontKind::Regular,
        14.0,
        "a·b\u{E000}c\u{FFFD}d\u{E001}e",
        400.0,
    );
    assert_eq!(literal, vec!["a·b\u{E001}E000c\u{FFFD}d\u{E001}E001e"]);
    assert!(!literal[0].contains(crate::text::WS_MARKER));
    assert!(te.can_render(crate::text::ESCAPE_INTRODUCER));
}

#[test]
fn renderer_is_usable_across_threads() {
    let r = std::sync::Arc::new(SkysurfRenderer::new());
    let handles: Vec<_> = ALL_PHASES
        .iter()
        .map(|&phase| {
            let r = std::sync::Arc::clone(&r);
            std::thread::spawn(move || {
                r.render_hud_pill(&sample_state(phase), 1.25)
                    .surface
                    .count_visible_pixels()
            })
        })
        .collect();
    for h in handles {
        assert!(h.join().unwrap() > 0);
    }
}

/// Rough frame-time report; run with `cargo test --release -p skysurf-ui -- --ignored --nocapture`.
#[test]
#[ignore]
fn bench_frame_times() {
    let r = SkysurfRenderer::new();
    let iters = 200;
    for phase in ALL_PHASES {
        let st = sample_state(phase);
        let _ = r.render_hud_pill(&st, 1.5);
        let t0 = std::time::Instant::now();
        for i in 0..iters {
            let mut st = st.clone();
            st.tick_ms = i * 16;
            std::hint::black_box(r.render_hud_pill(&st, 1.5));
        }
        println!(
            "HUD {phase:?}@1.5x: {:.3} ms/frame",
            t0.elapsed().as_secs_f64() * 1000.0 / iters as f64
        );
    }
    let now = 1_700_000_000_000u64;
    let ov = sample_overlay(now);
    let _ = r.render_overlay_canvas(&ov, 1920, 1080, 1.0);
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        std::hint::black_box(r.render_overlay_canvas(&ov, 1920, 1080, 1.0));
    }
    println!(
        "Overlay full 1920x1080: {:.3} ms/frame",
        t0.elapsed().as_secs_f64() * 1000.0 / 50.0
    );
    let mut light = ov.clone();
    light.annotations.clear();
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        std::hint::black_box(r.render_overlay_canvas(&light, 1920, 1080, 1.0));
    }
    println!(
        "Overlay cursor+ripples 1920x1080: {:.3} ms/frame",
        t0.elapsed().as_secs_f64() * 1000.0 / 50.0
    );
}

/// Overlay-only loop for profiling (`perf record ... -- --ignored bench_overlay_only`).
#[test]
#[ignore]
fn bench_overlay_only() {
    let r = SkysurfRenderer::new();
    let now = 1_700_000_000_000u64;
    let ov = sample_overlay(now);
    let t0 = std::time::Instant::now();
    for _ in 0..150 {
        std::hint::black_box(r.render_overlay_canvas(&ov, 1920, 1080, 1.0));
    }
    println!(
        "Overlay full 1920x1080: {:.3} ms/frame",
        t0.elapsed().as_secs_f64() * 1000.0 / 150.0
    );
}
