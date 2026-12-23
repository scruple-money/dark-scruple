use eframe::egui::{self, Button};
use thunder_orchard::{
    types::{Amount, ShieldedAddress},
    wallet::Payment,
};

use crate::{
    app::App,
    gui::util::{Task, UiExt as _, amount_edit},
    rpc_server::encode_memo,
};

#[derive(Default)]
struct Transfer {
    dest: String,
    amount: String,
    fee: String,
    memo: String,
    task: Task<String>,
}

impl Transfer {
    fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        ui.add(
            egui::TextEdit::singleline(&mut self.dest)
                .hint_text("destination address")
                .desired_width(250.),
        );
        amount_edit(ui, &mut self.amount, "amount");
        amount_edit(ui, &mut self.fee, "fee");
        ui.add(
            egui::TextEdit::singleline(&mut self.memo)
                .hint_text("memo, only visible to the recipient (optional)")
                .desired_width(250.),
        );
        let dest = self.dest.trim().parse::<ShieldedAddress>().ok();
        let amount = self.amount.parse::<Amount>().ok();
        let fee = self.fee.parse::<Amount>().ok();
        let memo = encode_memo(&self.memo).ok();
        let input = app.zip(dest).zip(amount).zip(fee).zip(memo);
        if ui
            .add_enabled(
                input.is_some() && !self.task.is_running(),
                Button::new("transfer"),
            )
            .clicked()
            && let Some(((((app, dest), value), fee), memo)) = input
        {
            let payment = Payment {
                address: dest,
                value,
                memo,
            };
            self.dest.clear();
            self.amount.clear();
            self.memo.clear();
            self.task.start(app, move |app| {
                let txid = app.send(Some(payment), None, fee)?;
                Ok(format!("Sent transaction {txid}"))
            });
        }
        if let Some(message) = self.task.show(ui) {
            ui.monospace_selectable_multiline(message.as_str());
        }
    }
}

struct Receive {
    address: Option<anyhow::Result<ShieldedAddress>>,
}

impl Receive {
    fn new(app: Option<&App>) -> Self {
        // The address is generated later, if there is no seed yet
        let address = app
            .filter(|app| app.wallet.has_seed().unwrap_or(false))
            .map(Self::get_last_address);
        Self { address }
    }

    fn get_last_address(app: &App) -> anyhow::Result<ShieldedAddress> {
        Ok(app.wallet.get_or_generate_last_address()?)
    }

    fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        let address = self
            .address
            .get_or_insert_with(|| Self::get_last_address(app));
        match address {
            Ok(address) => {
                ui.monospace_selectable_multiline(address.to_string());
            }
            Err(err) => {
                ui.monospace_selectable_multiline(format!("{err:#}"));
            }
        }
        if ui.button("generate").clicked() {
            *address =
                app.wallet.get_new_address().map_err(anyhow::Error::from);
        }
    }
}

pub(super) struct TransferReceive {
    transfer: Transfer,
    receive: Receive,
}

impl TransferReceive {
    pub fn new(app: Option<&App>) -> Self {
        Self {
            transfer: Transfer::default(),
            receive: Receive::new(app),
        }
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        egui::Panel::left("transfer")
            .exact_size(ui.available_width() / 2.)
            .resizable(false)
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.heading("Transfer");
                    self.transfer.show(app, ui);
                })
            });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.heading("Receive");
                self.receive.show(app, ui);
            })
        });
    }
}
