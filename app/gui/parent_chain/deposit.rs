use eframe::egui::{self, Button};
use thunder_orchard::types::wallet::ScrupleOutput;

use crate::{
    app::App,
    gui::util::{Task, UiExt as _},
};

/// Shows a scruple output that has to be paid, and announced once confirmed
#[derive(Default)]
pub(super) struct OutputView {
    announce: Task<String>,
}

impl OutputView {
    pub fn show(
        &mut self,
        app: &App,
        output: &ScrupleOutput,
        ui: &mut egui::Ui,
    ) {
        ui.label("Pay this scruple address from any scruple wallet:");
        ui.monospace_selectable_multiline(output.address.as_str());
        ui.label(
            "Once the payment is confirmed, announce it, so that scruple \
             miners sweep it. Keep these keys in order to announce it later:",
        );
        ui.monospace_selectable_multiline(output.fake_keys.join("\n"));
        if ui
            .add_enabled(!self.announce.is_running(), Button::new("announce"))
            .clicked()
        {
            let fake_keys = output.fake_keys.clone();
            self.announce.start(app, move |app| {
                let txid = app.announce_output(&fake_keys, None)?;
                Ok(format!("Announced in scruple transaction {txid}"))
            });
        }
        if let Some(message) = self.announce.show(ui) {
            ui.monospace_selectable_multiline(message.as_str());
        }
    }
}

#[derive(Default)]
pub(super) struct Deposit {
    output: Task<ScrupleOutput>,
    view: OutputView,
}

impl Deposit {
    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        ui.heading("Deposit from scruple");
        ui.label(
            "The amount of a deposit is public, but the coins are shielded \
             afterwards. Use a new address for each deposit.",
        );
        if ui
            .add_enabled(
                !self.output.is_running(),
                Button::new("new deposit address"),
            )
            .clicked()
        {
            self.view = OutputView::default();
            self.output.start(app, |app| {
                let address = app.wallet.get_new_deposit_address()?;
                Ok(app.deposit_output(address, None)?)
            });
        }
        if let Some(output) = self.output.show(ui) {
            self.view.show(app, output, ui);
        }
    }
}
