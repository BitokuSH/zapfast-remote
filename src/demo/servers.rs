//! Demo pages of remote mode (Phase 3 step 3.3): Settings > Servers with
//! one server connected and one that revoked this computer, a pairing
//! under way, the account switcher offering the servers, and the dialogs
//! that offer a server's accounts and forget a server. Everything is a
//! fixture: no link is opened and nothing is paired.

use crate::app::App;
use crate::model::{Dialog, Page};
use crate::remote::client::pair::PairError;
use crate::remote::client::servers::{MemoryCredentials, ServerId, ServerLinks, ServerRegistry};
use crate::remote::client::{ServerState, Stop};
use crate::remote::wire::{AccountSummary, RemoteAccountId};

/// Applies the demo flag `part` if it is one of these pages.
pub(super) fn apply(app: &mut App, part: &str) -> bool {
    match part {
        "servers" => {
            servers(app);
            app.page = Page::Settings;
            app.settings_search = crate::util::words(app.locale, crate::util::Words::Servers);
            app.remotes.window.error = Some(PairError::CodeRefused);
        }
        "servers-pairing" => {
            servers(app);
            app.page = Page::Settings;
            app.settings_search = crate::util::words(app.locale, crate::util::Words::Servers);
            app.remotes.window.secret = "zapfast-remote:1:demo-fixture".into();
            app.remotes.window.pairing = Some(ServerId("s3".into()));
        }
        "accounts-servers" => {
            servers(app);
            app.account_menu = true;
        }
        "server-accounts" => {
            servers(app);
            app.remotes.window.offer = Some((
                ServerId("s1".into()),
                vec![
                    AccountSummary {
                        account: RemoteAccountId("2".into()),
                        name: Some("Carmine (Home)".into()),
                        linked: true,
                    },
                    AccountSummary {
                        account: RemoteAccountId("3".into()),
                        name: None,
                        linked: false,
                    },
                ],
            ));
            app.dialog = Some(Dialog::ServerAccounts("s1".into()));
        }
        // The account on screen lives on the server that is retrying, or on
        // the one that revoked this computer: the banner says so, and the
        // composer is off.
        "server-reconnecting" => {
            servers(app);
            on_server(app, "s1");
            app.remotes.links.show_state(
                &ServerId("s1".into()),
                ServerState::Waiting {
                    attempt: 3,
                    retry_in: std::time::Duration::from_secs(8),
                },
            );
        }
        "server-revoked" => {
            servers(app);
            on_server(app, "s2");
        }
        "server-version" => {
            servers(app);
            on_server(app, "s1");
            app.remotes.links.show_state(
                &ServerId("s1".into()),
                ServerState::Stopped(Stop::VersionMismatch {
                    update: crate::remote::wire::Side::Client,
                }),
            );
        }
        "server-unlink" => {
            servers(app);
            on_server(app, "s1");
            app.page = Page::Settings;
            app.dialog = Some(Dialog::ConfirmUnlinkRemote(app.account().id.clone()));
        }
        // The linking screen of a first start: where the account runs, and
        // the form that pairs with a server.
        "link-place" | "link-place-server" => {
            app.accounts.truncate(1);
            app.active = 0;
            let account = app.account_mut();
            account.chats.clear();
            account.open_chat = None;
            account.link = crate::backend::LinkStatus::Unlinked {
                qr: None,
                pair_code: None,
                pairing_phone: None,
            };
            app.remotes.window.device_name = Some("Studio laptop".into());
            app.remotes.window.place = if part == "link-place" {
                crate::model::LinkPlace::Ask
            } else {
                crate::model::LinkPlace::Server
            };
        }
        "forget-server" => {
            servers(app);
            app.dialog = Some(Dialog::ConfirmForgetServer("s2".into()));
        }
        _ => return false,
    }
    true
}

/// Puts the account on screen on server `server`, as account 1 of it.
fn on_server(app: &mut App, server: &str) {
    let id = app.account().id.0.clone();
    app.roster.remote.insert(
        id,
        crate::settings::RemoteAccountRef {
            server: server.into(),
            account: "1".into(),
        },
    );
}

/// Two paired servers: one connected, one that revoked this computer.
fn servers(app: &mut App) {
    if !app.remotes.links.registry().servers.is_empty() {
        return;
    }
    let mut registry = ServerRegistry::default();
    let home = registry.add("home.example".into());
    let office = registry.add("office.example".into());
    let mut links = ServerLinks::new(registry, std::sync::Arc::new(MemoryCredentials::default()));
    links.show_state(
        &home,
        ServerState::Connected {
            accounts: Vec::new(),
        },
    );
    links.show_state(&office, ServerState::Stopped(Stop::Revoked));
    app.remotes.links = links;
    app.remotes.window.device_name = Some("Studio laptop".into());
}

#[cfg(test)]
mod tests {
    use super::super::apply_flags;
    use super::super::tests::{app, press_labelled, render};
    use super::{Page, ServerId, ServerState};

    /// The pages, in both themes.
    const PAGES: [&str; 22] = [
        "link-place",
        "link-place,light",
        "link-place-server",
        "link-place-server,light",
        "server-reconnecting",
        "server-reconnecting,light",
        "server-revoked",
        "server-revoked,light",
        "server-version",
        "server-version,light",
        "server-unlink",
        "server-unlink,light",
        "servers",
        "servers,light",
        "servers-pairing",
        "servers-pairing,light",
        "accounts-servers",
        "accounts-servers,light",
        "server-accounts",
        "server-accounts,light",
        "forget-server",
        "forget-server,light",
    ];

    /// What a screen reader is told is on screen after `page` settles.
    fn labels(page: &str) -> Vec<String> {
        let mut app = app();
        apply_flags(&mut app, Some(page));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        app.attach(&ctx);
        let mut labels = Vec::new();
        for _ in 0..3 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1180.0, 780.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let ctx = ui.ctx().clone();
                    app.background_frame(&ctx);
                    app.frame_ui(ui);
                },
            );
            output.textures_delta.clear();
            labels = output
                .platform_output
                .accesskit_update
                .expect("accessibility tree")
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().map(str::to_owned))
                .collect();
        }
        labels
    }

    #[test]
    fn every_servers_page_lays_out() {
        let ctx = egui::Context::default();
        for page in PAGES {
            let mut app = app();
            app.attach(&ctx);
            apply_flags(&mut app, Some(page));
            render(&mut app, &ctx);
            // Narrow, as a window beside another.
            for _ in 0..3 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(520.0, 640.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let ctx = ui.ctx().clone();
                        app.background_frame(&ctx);
                        app.frame_ui(ui);
                    },
                );
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn the_servers_page_lists_each_server_with_forget_and_the_form() {
        let shown = labels("servers");
        let forget = shown.iter().filter(|label| *label == "Forget").count();
        assert_eq!(forget, 2, "one Forget per server: {shown:?}");
        assert!(shown.contains(&"Pair".to_owned()), "{shown:?}");
    }

    #[test]
    fn the_switcher_offers_this_computer_and_each_server() {
        let shown = labels("accounts-servers");
        for wanted in ["On home.example", "On office.example"] {
            assert!(shown.contains(&wanted.to_owned()), "{wanted}: {shown:?}");
        }
        assert_eq!(
            shown.contains(&"On this computer".to_owned()),
            cfg!(feature = "local"),
            "{shown:?}"
        );
    }

    #[test]
    fn the_server_accounts_dialog_offers_each_account_and_a_new_one() {
        let shown = labels("server-accounts");
        for wanted in ["Carmine (Home)", "Account 3", "Link a new account"] {
            assert!(
                shown.iter().any(|label| label.contains(wanted)),
                "{wanted}: {shown:?}"
            );
        }
    }

    /// The account on screen sits behind a server that retries: the banner
    /// says so, the composer is gone, and nothing offers to pair again.
    /// What the banner says on `page`, and whether it offers pairing again.
    fn banner(page: &str) -> Option<(String, bool)> {
        let mut app = app();
        apply_flags(&mut app, Some(page));
        crate::ui::servers::banner_line(&app)
    }

    /// Whether the composer's controls are missing from `shown`.
    fn composer_off(shown: &[String]) -> bool {
        !shown
            .iter()
            .any(|label| label == "Attach" || label == "Message")
    }

    #[test]
    fn a_retrying_server_disables_the_account_without_a_pairing_step() {
        let shown = labels("server-reconnecting");
        let (said, pair) = banner("server-reconnecting").expect("a banner");
        assert!(said.contains("read-only here. Trying again"), "{said}");
        assert!(
            !pair && !shown.contains(&"Pair again".to_owned()),
            "{shown:?}"
        );
        assert!(composer_off(&shown), "{shown:?}");
        assert!(
            !composer_off(&labels("chat")),
            "the composer is there when up"
        );
    }

    /// A revoked computer is stopped for good: the banner names the reason
    /// and offers to pair again, which opens Settings > Servers.
    #[test]
    fn a_stopped_server_offers_to_pair_again() {
        let shown = labels("server-revoked");
        let (said, pair) = banner("server-revoked").expect("a banner");
        assert!(said.contains("revoked this computer"), "{said}");
        assert!(pair);
        assert!(shown.contains(&"Pair again".to_owned()), "{shown:?}");
        assert!(composer_off(&shown), "{shown:?}");

        let mut app = app();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        app.attach(&ctx);
        apply_flags(&mut app, Some("server-revoked"));
        render(&mut app, &ctx);
        press_labelled(&mut app, &ctx, "Pair again", egui::accesskit::Role::Button);
        render(&mut app, &ctx);
        assert_eq!(app.page, Page::Settings);
        assert_eq!(app.settings_search, "Servers");
    }

    /// An older app against a newer server cannot mend it by pairing: the
    /// banner says to update and has no pairing button.
    #[test]
    fn a_version_mismatch_says_to_update_and_offers_no_pairing() {
        let shown = labels("server-version");
        let (said, pair) = banner("server-version").expect("a banner");
        assert!(said.contains("Update ZapFast"), "{said}");
        assert!(!pair);
        assert!(!shown.contains(&"Pair again".to_owned()), "{shown:?}");
    }

    /// A reachable server leaves the account as it was.
    #[test]
    fn a_reachable_server_leaves_the_composer_and_no_banner() {
        let mut app = app();
        apply_flags(&mut app, Some("server-reconnecting"));
        assert!(app.server_down());
        assert!(!app.is_connected());
        app.remotes.links.show_state(
            &ServerId("s1".into()),
            ServerState::Connected {
                accounts: Vec::new(),
            },
        );
        assert!(!app.server_down());
    }

    #[test]
    fn unlinking_for_every_computer_asks_first_and_sends_only_when_confirmed() {
        use crate::backend::Command;
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = app();
        app.backend.record_demo_commands();
        app.attach(&ctx);
        apply_flags(&mut app, Some("server-unlink"));
        for _ in 0..8 {
            render(&mut app, &ctx);
        }
        let shown = labels("server-unlink");
        assert!(shown.contains(&"Unlink".to_owned()), "{shown:?}");
        assert!(shown.contains(&"Cancel".to_owned()), "{shown:?}");
        assert!(
            !app.backend
                .take_demo_commands()
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount)),
            "asking sends nothing"
        );

        // Cancel closes it and sends nothing.
        press_labelled(&mut app, &ctx, "Cancel", egui::accesskit::Role::Button);
        render(&mut app, &ctx);
        assert!(app.dialog.is_none());
        assert!(
            !app.backend
                .take_demo_commands()
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount))
        );

        // Confirming sends the request to the server.
        apply_flags(&mut app, Some("server-unlink"));
        for _ in 0..8 {
            render(&mut app, &ctx);
        }
        press_labelled(&mut app, &ctx, "Unlink", egui::accesskit::Role::Button);
        render(&mut app, &ctx);
        assert!(
            app.backend
                .take_demo_commands()
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount))
        );
        assert!(app.dialog.is_none());
    }

    /// Settings > Account offers the button on a server account only.
    #[test]
    fn the_unlink_button_is_on_server_accounts_only() {
        let ctx = egui::Context::default();
        for (flags, wanted) in [("server-unlink", true), ("chat", false)] {
            let mut app = app();
            app.attach(&ctx);
            apply_flags(&mut app, Some(flags));
            app.dialog = None;
            app.page = Page::Settings;
            assert_eq!(
                crate::ui::settings::account_button_labels(&app)
                    .iter()
                    .any(|label| label == "Unlink for all computers"),
                wanted,
                "{flags}"
            );
        }
    }
}
