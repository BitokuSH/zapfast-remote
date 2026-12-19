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
        "forget-server" => {
            servers(app);
            app.dialog = Some(Dialog::ConfirmForgetServer("s2".into()));
        }
        _ => return false,
    }
    true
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
    use super::super::tests::{app, render};

    /// The pages, in both themes.
    const PAGES: [&str; 10] = [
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
}
