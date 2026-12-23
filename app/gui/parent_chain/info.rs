use eframe::egui::{self, Button};
use thunder_orchard::{chain, mainchain::Tip, types::Amount};

use crate::{
    app::App,
    gui::util::{Task, UiExt as _, show_amount},
};

struct Inner {
    tip: Tip,
    wealth: Amount,
}

#[derive(Default)]
pub(super) struct Info {
    inner: Task<Inner>,
}

impl Info {
    fn refresh(&mut self, app: &App) {
        self.inner.start(app, |app| {
            let chain = app.node.chain();
            let tip = chain.main_chain().tip()?;
            let rotxn = chain.env().read_txn().map_err(chain::Error::from)?;
            let wealth = chain.state().get_pool_value(&rotxn)?;
            Ok(Inner { tip, wealth })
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
        let main_chain = app.node.chain().main_chain();
        let mut rows = vec![
            ("Network", main_chain.network().to_string()),
            ("Drivechain slot", main_chain.slot().to_string()),
        ];
        if let Some(Inner { tip, wealth }) = self.inner.show(ui) {
            rows.extend([
                ("Scruple tip height", tip.main_ref.height.to_string()),
                ("Scruple tip hash", tip.main_ref.hash.to_string()),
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
