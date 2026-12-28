//! First-run homeserver prompt for `--matrix`.
//!
//! When the user has not configured a Matrix homeserver, collect its URL before any Matrix
//! network request. The value is remembered locally; sign-in tokens stay in the OS keyring.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::title_bar::{TITLE_BAR_HEIGHT, app_icon_image};
use crate::app_state::AppState;
use crate::i18n::tr;
use crate::theme;

const LOGO_SIZE: f32 = 64.;
const FORM_WIDTH: f32 = 360.;
const GAP: f32 = 12.;

pub struct MatrixHomeserverPrompt {
    app: Entity<AppState>,
    input: Entity<InputState>,
    submitting: bool,
    _subscription: Subscription,
}

impl MatrixHomeserverPrompt {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("auth.matrix_homeserver.placeholder"))
        });
        input.update(cx, |state, cx| state.focus(window, cx));
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        MatrixHomeserverPrompt {
            app,
            input,
            submitting: false,
            _subscription: subscription,
        }
    }

    fn on_input_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => self.submit(window, cx),
            _ => {}
        }
    }

    fn homeserver(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }
        let homeserver = self.homeserver(cx);
        if homeserver.is_empty() {
            return;
        }
        self.submitting = true;
        self.app.update(cx, |state, cx| {
            state.submit_matrix_homeserver(homeserver.clone(), cx)
        });
        if !self.app.read(cx).matrix_homeserver_setup {
            self.app.update(cx, |state, cx| {
                state.begin_matrix_sign_in(homeserver, cx);
            });
        } else {
            self.submitting = false;
        }
        cx.notify();
    }
}

impl Render for MatrixHomeserverPrompt {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.app.read(cx).matrix_homeserver_setup {
            return div().into_any_element();
        }
        let submitting = self.submitting;
        let error = self.app.read(cx).matrix_homeserver_setup_error.clone();
        let app_icon = crate::active_appearance::current(cx).app_icon;
        v_flex()
            .id("matrix-homeserver-prompt")
            .debug_selector(|| "shell/matrix-homeserver-prompt".into())
            .occlude()
            .absolute()
            .top(px(TITLE_BAR_HEIGHT))
            .left_0()
            .right_0()
            .bottom_0()
            .items_center()
            .justify_center()
            .gap(px(GAP))
            .bg(theme::background())
            .child(img(app_icon_image(app_icon)).size(px(LOGO_SIZE)))
            .child(
                div()
                    .text_size(px(15.))
                    .text_color(theme::text())
                    .child(tr("auth.matrix_homeserver.title")),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(theme::text_muted())
                    .max_w(px(FORM_WIDTH))
                    .child(tr("auth.matrix_homeserver.hint")),
            )
            .child(
                div()
                    .w(px(FORM_WIDTH))
                    .child(Input::new(&self.input).disabled(submitting)),
            )
            .when_some(error, |form, error| {
                form.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .max_w(px(FORM_WIDTH))
                        .child(error),
                )
            })
            .child(
                Button::new("matrix-homeserver-submit")
                    .primary()
                    .label(tr("auth.matrix_homeserver.continue"))
                    .disabled(submitting)
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            )
            .into_any_element()
    }
}
