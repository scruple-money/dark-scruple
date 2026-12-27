use dark_scruple::types::{Amount, MainBlockHash};
use dark_scruple_app_rpc_api::node::RpcClient as _;
use eframe::egui::{self, Button};

use crate::{
    app::App,
    gui::util::{Task, UiExt as _, show_amount},
};

struct Inner {
    tip_hash: MainBlockHash,
    wealth: Amount,
}

#[derive(Default)]
pub(super) struct Info {
    inner: Task<Inner>,
}

impl Info {
    fn refresh(&mut self, app: &App) {
        self.inner.start(app, |app| {
            let node = &app.client.node;
            let inner = node.wait(async {
                let wealth = node.client.sidechain_wealth().await?;
                Ok(Inner {
                    tip_hash: node
                        .client
                        .get_best_mainchain_block_hash()
                        .await?,
                    wealth: Amount::from_grains(wealth),
                })
            })?;
            Ok(inner)
        });
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        if self.inner.is_idle()
            || ui
                .add_enabled(!self.inner.is_running(), Button::new("Refresh"))
                .clicked()
        {
            self.refresh(app);
        }
        let mut rows = Vec::new();
        if let Some(status) = app.status() {
            rows.extend([
                ("Network", status.info.network.clone()),
                ("Drivechain slot", status.info.slot.to_string()),
            ]);
        }
        if let Some(Inner { tip_hash, wealth }) = self.inner.show(ui) {
            rows.extend([
                ("Scruple tip hash", tip_hash.to_string()),
                ("Sidechain wealth", show_amount(*wealth)),
            ]);
        }
        for (title, value) in rows {
            ui.horizontal(|ui| {
                ui.monospace(format!("{title}: "));
                ui.monospace_selectable_singleline(false, value);
            });
        }
    }
}
