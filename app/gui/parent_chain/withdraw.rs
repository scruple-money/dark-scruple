use dark_scruple::types::{
    Amount, PendingWithdrawal, ScrupleAddress, Withdrawal,
    wallet::ScrupleOutput,
};
use eframe::egui::{self, Button};

use super::deposit::OutputView;
use crate::{
    app::App,
    gui::util::{Task, UiExt as _, amount_edit, show_amount},
};

#[derive(Default)]
pub(super) struct Withdraw {
    receiver: String,
    amount: String,
    fee: String,
    withdrawal: Task<String>,
    proposal: Task<Option<ScrupleOutput>>,
    proposal_view: OutputView,
}

impl Withdraw {
    fn show_form(&mut self, app: &App, ui: &mut egui::Ui) {
        ui.heading("Withdraw to scruple");
        ui.label(
            "The scruple address and the amount of a withdrawal are public. \
             Withdrawals that pay the highest fees are included first, once \
             there is no other bundle waiting to be paid.",
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.receiver)
                .hint_text("scruple address")
                .desired_width(250.),
        );
        amount_edit(ui, &mut self.amount, "amount");
        amount_edit(ui, &mut self.fee, "fee");
        let receiver = self.receiver.trim().parse::<ScrupleAddress>().ok();
        let payout = self.amount.parse::<Amount>().ok();
        let fee = self.fee.parse::<Amount>().ok();
        let input = receiver.zip(payout).zip(fee);
        if ui
            .add_enabled(
                input.is_some() && !self.withdrawal.is_running(),
                Button::new("withdraw"),
            )
            .clicked()
            && let Some(((receiver, payout), fee)) = input
        {
            self.receiver.clear();
            self.amount.clear();
            self.withdrawal.start(app, move |app| {
                let withdrawal = Withdrawal { receiver, payout };
                let txid = app.send(None, Some(withdrawal), fee)?;
                Ok(format!("Sent transaction {txid}"))
            });
        }
        if let Some(message) = self.withdrawal.show(ui) {
            ui.monospace_selectable_multiline(message.as_str());
        }
    }

    fn show_pending(
        &mut self,
        app: &App,
        pending: &[PendingWithdrawal],
        ui: &mut egui::Ui,
    ) {
        ui.heading("Pending withdrawals");
        if pending.is_empty() {
            ui.label("No pending withdrawals");
            return;
        }
        let main_chain = app.node.chain().main_chain();
        egui::Grid::new("pending").striped(true).show(ui, |ui| {
            for title in ["height", "amount", "scruple address"] {
                ui.monospace(title);
            }
            ui.end_row();
            for pending in pending {
                let Withdrawal { receiver, payout } = &pending.withdrawal;
                ui.monospace(pending.height.to_string());
                ui.monospace(show_amount(*payout));
                ui.monospace(main_chain.format_address(receiver));
                ui.end_row();
            }
        });
        ui.label(format!(
            "Scruple miners vote on bundles of withdrawals. Anyone can \
             propose the next bundle, by paying at least {}.",
            show_amount(Amount::from_grains(
                scruple::drivechain::PROPOSAL_BOND
            )),
        ));
        if ui
            .add_enabled(
                !self.proposal.is_running(),
                Button::new("propose bundle"),
            )
            .clicked()
        {
            self.proposal_view = OutputView::default();
            self.proposal
                .start(app, |app| Ok(app.proposal_output(None)?));
        }
        match self.proposal.show(ui) {
            Some(Some(output)) => {
                ui.label(
                    "The bond is not returned. In order to get it back, use \
                     create-proposal-output with a refund key.",
                );
                self.proposal_view.show(app, output, ui);
            }
            Some(None) => {
                ui.label(
                    "Nothing to propose: the bundle is approved already, or \
                     can still get more withdrawals",
                );
            }
            None => (),
        }
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            self.show_form(app, ui);
            ui.separator();
            match app.pending_withdrawals() {
                Ok(pending) => self.show_pending(app, &pending, ui),
                Err(err) => {
                    ui.monospace_selectable_multiline(format!(
                        "{:#}",
                        anyhow::Error::from(err)
                    ));
                }
            }
        });
    }
}
