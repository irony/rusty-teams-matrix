//! Matrix Authentication Service (MAS) sign-in dialog for `--matrix`.
//!
//! The user continues in the OS browser to the homeserver's MAS page. The loopback callback
//! completes OAuth Authorization Code + PKCE and stores the returned access and refresh tokens
//! only in the OS keyring.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::v_flex;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app_state::AppState;
use crate::i18n::tr;
use crate::theme;

const DIALOG_WIDTH: f32 = 460.;
const GAP: f32 = 12.;
const HINT_SIZE: f32 = 13.;
const ERROR_SIZE: f32 = 12.;

/// Opens the Matrix sign-in dialog. The continue action starts real OAuth/MAS sign-in.
pub fn open_matrix_sign_in_dialog(
    state: Entity<AppState>,
    homeserver: String,
    window: &mut Window,
    cx: &mut App,
) {
    let host = homeserver.clone();
    let submitting = state.read(cx).matrix_sign_in_submitting;
    let error = state.read(cx).matrix_sign_in_error.clone();
    window.open_dialog(cx, move |dialog: Dialog, _, _| {
        let state = state.clone();
        let host = host.clone();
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
                    .child(
                        div()
                            .text_size(px(HINT_SIZE))
                            .text_color(theme::text())
                            .child(host.clone()),
                    )
                    .when_some(error.clone(), |form, error| {
                        form.child(
                            div()
                                .text_size(px(ERROR_SIZE))
                                .text_color(theme::red_soft())
                                .child(error),
                        )
                    }),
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
                            .label(if submitting {
                                tr("auth.splash.signing_in")
                            } else {
                                tr("auth.matrix_sign_in.continue")
                            })
                            .on_click(move |_, window, cx| {
                                state.update(cx, |state, cx| {
                                    state.begin_matrix_sign_in(host.clone(), cx)
                                });
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}
