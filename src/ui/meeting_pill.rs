use super::{AppState, theme::*};
#[cfg(target_os = "linux")]
use gpui::layer_shell::*;
use gpui::{
    App, AppContext, Bounds, BoxShadow, Context, Entity, FontFeatures, Render, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, point,
    prelude::*, px, size,
};
use gpui_kit::component::{
    Icon, Sizable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
};
use std::time::Instant;
use typeaside::engine::{Command, MeetingStatus};

const WIDTH: f32 = 156.;
/// Room for the 28px blur plus its 10px drop on the sides facing the screen.
const GUTTER: f32 = 40.;
/// Distance from the screen corner; the shadow is cut there by the screen edge itself.
const INSET: f32 = 12.;

/// Floating timer with pause and stop that stays up for the whole meeting.
pub struct MeetingPill {
    state: Entity<AppState>,
    entered: Instant,
    #[cfg(target_os = "linux")]
    input_region: bool,
}

pub fn elapsed(status: &MeetingStatus) -> String {
    let seconds = status.started.elapsed().unwrap_or_default().as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn control(
    id: &'static str,
    label: &'static str,
    content: impl IntoElement,
    command: Command,
    cx: &mut Context<MeetingPill>,
) -> Button {
    let p = palette(cx);
    Button::new(id)
        .custom(
            ButtonCustomVariant::new(cx)
                .foreground(p.muted)
                .hover(p.border)
                .active(p.border),
        )
        .with_size(px(26.))
        .size(px(26.))
        .p_0()
        .rounded_full()
        .accessibility_label(label)
        .child(content)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.state.read(cx).command(command.clone());
        }))
}

impl Render for MeetingPill {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let opacity = (self.entered.elapsed().as_secs_f32() / ENTER_FADE).min(1.);
        if opacity < 1. {
            window.request_animation_frame();
        }
        #[cfg(target_os = "linux")]
        if !self.input_region {
            self.input_region = true;
            window.set_input_region(Some(&[Bounds::new(
                point(px(GUTTER), px(GUTTER)),
                size(px(WIDTH), px(PILL_HEIGHT)),
            )]));
        }
        let status = self.state.read(cx).meeting;
        let paused = status.is_some_and(|status| status.paused);
        let time = status.as_ref().map(elapsed).unwrap_or_default();
        div().size_full().font_family("Inter").child(
            div()
                .absolute()
                .left(px(GUTTER))
                .top(px(GUTTER))
                .w(px(WIDTH))
                .h(px(PILL_HEIGHT))
                .rounded(px(PILL_HEIGHT / 2.))
                .bg(p.pill)
                .border_1()
                .border_color(p.pill_border)
                .shadow(vec![BoxShadow {
                    color: p.shadow,
                    offset: point(px(0.), px(10.)),
                    blur_radius: px(28.),
                    spread_radius: px(0.),
                    inset: false,
                }])
                .opacity(opacity)
                .flex()
                .items_center()
                .gap(px(8.))
                .pl(px(14.))
                .pr(px(5.))
                .child(div().size(px(8.)).flex_none().rounded_full().bg(if paused {
                    p.muted
                } else {
                    p.red
                }))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(13.))
                        .text_color(if paused { p.muted } else { p.fg })
                        .font_features(FontFeatures(vec![("tnum".into(), 1)].into()))
                        .child(time),
                )
                .child(control(
                    "meeting-pill-pause",
                    if paused {
                        "Resume meeting"
                    } else {
                        "Pause meeting"
                    },
                    Icon::default()
                        .path(if paused {
                            "icons/play.svg"
                        } else {
                            "icons/pause.svg"
                        })
                        .size(px(14.)),
                    Command::PauseMeeting,
                    cx,
                ))
                .child(control(
                    "meeting-pill-stop",
                    "Stop meeting",
                    div().size(px(10.)).rounded(px(2.)).bg(p.red),
                    Command::Meeting,
                    cx,
                )),
        )
    }
}

pub fn open(state: Entity<AppState>, cx: &mut App) -> anyhow::Result<WindowHandle<MeetingPill>> {
    let surface = size(px(GUTTER + WIDTH + INSET), px(GUTTER + PILL_HEIGHT + INSET));
    #[cfg(not(target_os = "linux"))]
    let display = cx.primary_display();
    #[cfg(not(target_os = "linux"))]
    let origin = display.as_ref().map_or(point(px(0.), px(0.)), |display| {
        let bounds = display.bounds();
        point(
            bounds.origin.x + bounds.size.width - surface.width,
            bounds.origin.y + bounds.size.height - surface.height,
        )
    });
    let handle = cx.open_window(
        WindowOptions {
            titlebar: None,
            focus: false,
            app_id: Some("typeaside-meeting".into()),
            window_background: WindowBackgroundAppearance::Transparent,
            #[cfg(target_os = "linux")]
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(0.)),
                surface,
            ))),
            #[cfg(target_os = "linux")]
            kind: WindowKind::LayerShell(LayerShellOptions {
                namespace: "typeaside-meeting".into(),
                layer: Layer::Overlay,
                anchor: Anchor::BOTTOM | Anchor::RIGHT,
                keyboard_interactivity: KeyboardInteractivity::None,
                margin: Some((px(0.), px(0.), px(0.), px(0.))),
                ..Default::default()
            }),
            #[cfg(not(target_os = "linux"))]
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, surface))),
            #[cfg(not(target_os = "linux"))]
            display_id: display.map(|display| display.id()),
            #[cfg(not(target_os = "linux"))]
            kind: WindowKind::PopUp,
            #[cfg(not(target_os = "linux"))]
            is_movable: false,
            #[cfg(not(target_os = "linux"))]
            is_resizable: false,
            #[cfg(not(target_os = "linux"))]
            is_minimizable: false,
            ..Default::default()
        },
        |window, cx| {
            #[cfg(target_os = "linux")]
            window.set_input_region(Some(&[]));
            cx.new(|cx| {
                super::theme::apply(state.read(cx).config.theme, window.appearance(), cx);
                cx.observe_window_appearance(window, |this: &mut MeetingPill, window, cx| {
                    super::theme::apply(this.state.read(cx).config.theme, window.appearance(), cx);
                    cx.notify();
                })
                .detach();
                cx.observe(&state, |_, _, cx| cx.notify()).detach();
                MeetingPill {
                    state,
                    entered: Instant::now(),
                    #[cfg(target_os = "linux")]
                    input_region: false,
                }
            })
        },
    )?;
    #[cfg(not(target_os = "linux"))]
    handle.update(cx, |_, window, _| super::overlay::borderless(window))?;
    Ok(handle)
}
