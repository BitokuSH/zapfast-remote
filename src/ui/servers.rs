//! Settings > Servers (remote mode, Phase 3 step 3.3): the paired servers
//! with their connection state and a way to forget each, and the form that
//! pairs with a new one from the secret `zapfast-server pair` printed. Also
//! the two dialogs it leads to: forgetting a server, and adding one of a
//! server's accounts.
//!
//! The words live in [`crate::util::words`], which the translation
//! template reads.

use egui::{Align, Layout, Sense, vec2};

use crate::app::App;
use crate::app::servers::{default_device_name, state_text};
use crate::model::{Action, Dialog, LinkPlace};
use crate::remote::client::servers::ServerId;
use crate::theme;
use crate::util::{Words, words};

use super::widgets;

/// Ids of the form's fields, for focus and tests.
pub const SECRET_ID: &str = "servers-secret";
pub const DEVICE_NAME_ID: &str = "servers-device-name";

/// Height of one account row in the server accounts dialog.
const ACCOUNT_ROW: f32 = 44.0;

/// The words Settings search finds the section by.
pub fn keywords(locale: crate::i18n::Locale) -> Vec<String> {
    [
        Words::Servers,
        Words::PairingSecret,
        Words::DeviceName,
        Words::Pair,
        Words::Forget,
    ]
    .into_iter()
    .map(|word| words(locale, word))
    .collect()
}

/// The server account's banner: what is wrong and, if pairing again would
/// mend it, the button for it. `None` while the server is reached or the
/// account is local. An account this computer keeps a copy of says it is
/// read-only while its server is retried (ADR-009).
pub fn banner_line(app: &App) -> Option<(String, bool)> {
    let reach = app.server_reach()?;
    if reach == crate::remote::client::Reach::Reconnecting && app.is_linked() {
        return Some((words(app.locale, Words::ServerBannerReadOnly), false));
    }
    crate::app::servers::reach_text(app.locale, reach)
}

/// The banner while the server is reached again and this computer catches
/// up with it, before sending is back (step 5.6); `None` otherwise.
pub fn catching_up_line(app: &App) -> Option<String> {
    app.catching_up()
        .then(|| words(app.locale, Words::ServerCatchingUp))
}

/// The section's contents.
pub fn page(ui: &mut egui::Ui, app: &mut App) {
    let palette = app.palette;
    let locale = app.locale;
    theme::paragraph(
        ui,
        words(locale, Words::ServersIntro),
        theme::regular(12.5),
        palette.secondary,
    );
    ui.add_space(8.0);
    let servers: Vec<(ServerId, String)> = app
        .remotes
        .links
        .registry()
        .servers
        .iter()
        .map(|server| (server.id.clone(), server.name.clone()))
        .collect();
    for (id, name) in servers {
        let state = app.remotes.links.state(&id);
        let (said, trouble) = state_text(locale, state.as_ref());
        let forget = words(locale, Words::Forget);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - 160.0).max(120.0));
                widgets::rich_text(ui, &name, theme::medium(14.0), palette.text);
                // A refusal says what to do, so it wraps.
                theme::paragraph(
                    ui,
                    said,
                    theme::regular(12.5),
                    if trouble {
                        palette.danger
                    } else {
                        palette.secondary
                    },
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::pill_button(ui, &palette, &forget, false).clicked() {
                    app.actions
                        .push(Action::ShowDialog(Dialog::ConfirmForgetServer(
                            id.0.clone(),
                        )));
                }
            });
        });
        ui.add_space(10.0);
    }
    form(ui, app);
}

/// The linking screen before the first account: whether it runs on a server
/// or on this computer and, for a server, the servers paired already and
/// the form that pairs with one.
pub fn link_place(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    if app.remotes.window.place != LinkPlace::Server {
        theme::text(
            ui,
            words(locale, Words::WhereToRun),
            theme::semibold(16.0),
            palette.text,
        );
        let mut places = vec![(
            Words::OnYourServer,
            Words::OnYourServerNote,
            LinkPlace::Server,
        )];
        if cfg!(feature = "local") {
            places.push((
                Words::OnThisComputer,
                Words::OnThisComputerNote,
                LinkPlace::Here,
            ));
        }
        for (label, note, place) in places {
            ui.add_space(12.0);
            let primary = place == LinkPlace::Server;
            if theme::pill_button(ui, &palette, &words(locale, label), primary).clicked() {
                app.actions.push(Action::ChooseLinkPlace(place));
            }
            theme::paragraph(
                ui,
                words(locale, note),
                theme::regular(12.5),
                palette.secondary,
            );
        }
        return;
    }
    if app.remotes.window.link_when_up.is_some() || !app.remotes.window.asking.is_empty() {
        super::login::busy(ui, palette.accent, &words(locale, Words::ServerConnecting));
        return;
    }
    let servers: Vec<(ServerId, String)> = app
        .remotes
        .links
        .registry()
        .servers
        .iter()
        .map(|server| (server.id.clone(), server.name.clone()))
        .collect();
    for (id, name) in servers {
        let state = app.remotes.links.state(&id);
        let up = state.as_ref().is_some_and(|state| state.is_connected());
        let label = words(locale, Words::OnServer).replace("{server}", &name);
        if ui
            .add_enabled_ui(up, |ui| theme::pill_button(ui, &palette, &label, true))
            .inner
            .clicked()
        {
            app.actions.push(Action::AddAccountOn(id.0));
        }
        if !up {
            let (said, _) = state_text(locale, state.as_ref());
            theme::paragraph(ui, said, theme::regular(12.5), palette.secondary);
        }
        ui.add_space(8.0);
    }
    theme::paragraph(
        ui,
        words(locale, Words::PairFirstNote),
        theme::regular(13.0),
        palette.secondary,
    );
    ui.add_space(4.0);
    ui.allocate_ui_with_layout(
        vec2(360.0_f32.min(ui.available_width()), 0.0),
        Layout::top_down(Align::Min),
        |ui| form(ui, app),
    );
    if theme::link(
        ui,
        words(locale, Words::ChooseAgain),
        theme::medium(13.0),
        palette.link,
    )
    .clicked()
    {
        app.actions.push(Action::ChooseLinkPlace(LinkPlace::Ask));
    }
}

/// Under this computer's own QR code: the way to a server instead.
pub fn use_server_instead(app: &mut App, ui: &mut egui::Ui) {
    if !app.may_choose_link_place() {
        return;
    }
    let palette = app.palette;
    ui.add_space(6.0);
    if theme::link(
        ui,
        words(app.locale, Words::UseServerInstead),
        theme::medium(13.0),
        palette.link,
    )
    .clicked()
    {
        app.actions.push(Action::ChooseLinkPlace(LinkPlace::Server));
    }
}

/// The server whose account the linking screen shows; `None` for one of
/// this computer.
pub fn linking_server(app: &App) -> Option<String> {
    app.roster
        .remote_of(&app.account().id)
        .map(|place| server_label(app, &place.server))
}

/// The pairing form: the secret, this computer's name, and Pair.
fn form(ui: &mut egui::Ui, app: &mut App) {
    let palette = app.palette;
    let locale = app.locale;
    let busy = app.remotes.window.pairing.is_some();
    let width = 360.0_f32.min(ui.available_width());
    let mut submit = false;
    let secret_id = egui::Id::unique(SECRET_ID);
    submit |= ui.memory(|memory| memory.has_focus(secret_id))
        && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
    ui.add_enabled(
        !busy,
        egui::TextEdit::singleline(&mut app.remotes.window.secret)
            .id(secret_id)
            .password(true)
            .hint_text(words(locale, Words::PairingSecret))
            .font(theme::regular(13.0))
            .desired_width(width),
    );
    ui.add_space(4.0);
    widgets::rich_text(
        ui,
        &words(locale, Words::DeviceName),
        theme::medium(13.0),
        palette.text,
    );
    let name = app
        .remotes
        .window
        .device_name
        .get_or_insert_with(default_device_name);
    ui.add_enabled(
        !busy,
        egui::TextEdit::singleline(name)
            .id(egui::Id::unique(DEVICE_NAME_ID))
            .char_limit(64)
            .font(theme::regular(13.0))
            .desired_width(width),
    );
    widgets::rich_text(
        ui,
        &words(locale, Words::DeviceNameNote),
        theme::regular(12.0),
        palette.secondary,
    );
    if let Some(error) = app.remotes.window.error {
        ui.add_space(2.0);
        theme::paragraph(ui, error.text(locale), theme::regular(12.5), palette.danger);
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let ready = !busy && !app.remotes.window.secret.trim().is_empty();
        submit |= ui
            .add_enabled_ui(ready, |ui| {
                theme::pill_button(ui, &palette, &words(locale, Words::Pair), true)
            })
            .inner
            .clicked();
        if busy {
            theme::spinner(ui, 16.0, palette.accent);
            widgets::rich_text(
                ui,
                &words(locale, Words::Pairing),
                theme::regular(12.5),
                palette.secondary,
            );
        }
    });
    ui.add_space(10.0);
    if submit && !busy && !app.remotes.window.secret.trim().is_empty() {
        app.actions.push(Action::PairServer);
    }
}

/// The name a server is shown by, or its id if it is gone.
fn server_label(app: &App, id: &str) -> String {
    app.remotes
        .links
        .registry()
        .get(&ServerId(id.to_owned()))
        .map_or_else(|| id.to_owned(), |server| server.name.clone())
}

/// Asks before forgetting a server.
pub fn confirm_forget(app: &mut App, ui: &mut egui::Ui, id: &str) {
    let locale = app.locale;
    let body = words(locale, Words::ForgetServerBody).replace("{server}", &server_label(app, id));
    let note = words(locale, Words::ForgetServerNote);
    super::dialogs::confirm_destructive(
        app,
        ui,
        &words(locale, Words::ForgetServerQuestion),
        &[&body, &note],
        &words(locale, Words::Forget),
        [Action::ForgetServer(id.to_owned())],
    );
}

/// Asks before unlinking a server account for every computer.
pub fn confirm_unlink(app: &mut App, ui: &mut egui::Ui, id: &crate::model::AccountId) {
    let locale = app.locale;
    let server = app
        .roster
        .remote_of(id)
        .map_or_else(String::new, |place| server_label(app, &place.server));
    let body = words(locale, Words::UnlinkRemoteBody).replace("{server}", &server);
    let note = words(locale, Words::UnlinkRemoteNote);
    super::dialogs::confirm_destructive(
        app,
        ui,
        &words(locale, Words::UnlinkRemoteQuestion),
        &[&body, &note],
        &words(locale, Words::UnlinkRemoteButton),
        [Action::UnlinkRemoteAccount(id.clone())],
    );
}

/// Offers the server's accounts this computer lacks, and a new one.
pub fn server_accounts(app: &mut App, ui: &mut egui::Ui, id: &str) {
    let palette = app.palette;
    let locale = app.locale;
    let heading = words(locale, Words::AddFromServer).replace("{server}", &server_label(app, id));
    super::dialogs::title(ui, app, &heading);
    theme::paragraph(
        ui,
        words(locale, Words::AddFromServerBody),
        theme::regular(13.5),
        palette.text,
    );
    let offered = app
        .remotes
        .window
        .offer
        .as_ref()
        .filter(|(server, _)| server.0 == id)
        .map(|(_, accounts)| accounts.clone())
        .unwrap_or_default();
    for summary in offered {
        let name = summary
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| {
                words(locale, Words::ServerAccount).replace("{number}", &summary.account.0)
            });
        let detail = if summary.linked {
            String::new()
        } else {
            words(locale, Words::NotLinked)
        };
        let width = ui.available_width();
        let (rect, response) = ui.allocate_exact_size(vec2(width, ACCOUNT_ROW), Sense::click());
        if response.hovered() {
            widgets::highlight_card(ui, &palette, rect, palette.surface_hover);
        }
        let painter = ui.painter_at(rect);
        let left = rect.left() + 10.0;
        if detail.is_empty() {
            painter.text(
                egui::pos2(left, rect.center().y),
                egui::Align2::LEFT_CENTER,
                &name,
                theme::medium(14.0),
                palette.text,
            );
        } else {
            painter.text(
                egui::pos2(left, rect.center().y - 8.0),
                egui::Align2::LEFT_CENTER,
                &name,
                theme::medium(14.0),
                palette.text,
            );
            painter.text(
                egui::pos2(left, rect.center().y + 9.0),
                egui::Align2::LEFT_CENTER,
                &detail,
                theme::regular(12.5),
                palette.secondary,
            );
        }
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name.clone()));
        if response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            app.actions.push(Action::AddRemoteAccount {
                server: id.to_owned(),
                account: summary.account.0.clone(),
            });
            app.actions.push(Action::CloseDialog);
        }
    }
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::pill_button(ui, &palette, &words(locale, Words::LinkNewAccount), true)
                .clicked()
            {
                app.actions.push(Action::LinkNewAccountOn(id.to_owned()));
                app.actions.push(Action::CloseDialog);
            }
            if theme::pill_button(ui, &palette, &words(locale, Words::Cancel), false).clicked() {
                app.actions.push(Action::CloseDialog);
            }
        });
    });
}
