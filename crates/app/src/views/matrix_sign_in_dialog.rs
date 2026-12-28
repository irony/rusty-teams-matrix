//! Matrix access-token sign-in dialog for `--matrix`.
//!
//! Berget's homeserver signs in through its SSO flow in Element. The resulting Matrix access
//! token is pasted here, validated with `/account/whoami`, and stored only in the OS keyring.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{WindowExt as _, v_flex};
use gpui_kit::*;

use crate::app_state::AppState;
use crate::i18n::tr;
use crate::theme;

const DIALOG_WIDTH: f32 = 460.;
const GAP: f32 = 12.;
const HINT_SIZE: f32 = 12.;
const ERROR_SIZE: f32 = 12.;

/// Opens the Matrix sign-in dialog. `homeserver` is shown to the user and sent with the token.
pub fn open_matrix_sign_in_dialog(
    state: Entity<AppState>,
    homeserver: String,
    window: &mut Window,
    cx: &mut App,
) {
    let input = cx.new(|cx| {
        let mut input = InputState::new(window, cx)
            .placeholder(tr("auth.matrix_sign_in.token_placeholder"))
            .masked(true);
        input.set_masked(true, window, cx);
        input
    });
    let field = input.clone();
    let submit_state = state.clone();
    let submit_input = input.clone();
    let submit_host = homeserver.clone();
    window.open_dialog(cx, move |dialog: Dialog, _, _cx| {
        let state = submit_state.clone();
        let submit_input = submit_input.clone();
        let field = submit_input.clone();
        let host = submit_host.clone();
        let submit = move |window: &mut Window, cx: &mut App| {
            let token = submit_input.read(cx).value().to_string();
            if token.trim().is_empty() {
                return;
            }
            submit_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            state.update(cx, |state, cx| state.submit_matrix_token(host.clone(), token, cx));
            window.close_dialog(cx);
        };
        let submit_button = submit.clone();
        dialog
            .title(tr("auth.matrix_sign_in.title"))
            .w(px(DIALOG_WIDTH))
            .child(
                v_flex()
                    .debug_selector(|| "matrix-sign-in-dialog".into())
                    .gap(px(GAP))
                    .child(
                        div()
                            .text_size(px(HINT_SIZE))
                            .text_color(theme::text_muted())
                            .child(tr("auth.matrix_sign_in.hint")),
                    )
                    .child(div().text_size(px(HINT_SIZE)).text_color(theme::text_muted()).child(homeserver.clone()))
                    .child(Input::new(&field))
                    .child(
                        div()
                            .text_size(px(ERROR_SIZE))
                            .text_color(theme::red_soft())
                            .child(tr("auth.matrix_sign_in.token_hint")),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("matrix-sign-in-cancel")
                            .label(tr("common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("matrix-sign-in-submit")
                            .primary()
                            .label(tr("auth.sign_in"))
                            .on_click(move |_, window, cx| submit_button(window, cx)),
                    ),
            )
    });
    window.defer(cx, move |window, cx| {
        field.update(cx, |input, cx| input.focus(window, cx));
    });
}

