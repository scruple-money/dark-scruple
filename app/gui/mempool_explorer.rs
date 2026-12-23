use eframe::egui;
use thunder_orchard::types::{Amount, Transaction, Txid};

use crate::app::App;

use super::util::{UiExt as _, show_amount, show_size};

#[derive(Default)]
pub struct MemPoolExplorer {
    current: Option<Txid>,
}

fn get_transactions(app: &App) -> Option<Vec<Transaction>> {
    let chain = app.node.chain();
    let rotxn = chain.env().read_txn().ok()?;
    chain.mempool().take_all(&rotxn).ok()
}

/// Shows all there is to know about a transaction, which is not much
fn show_transaction(app: &App, transaction: &Transaction, ui: &mut egui::Ui) {
    let fee = transaction.get_fee().unwrap_or(Amount::ZERO);
    let mut rows = vec![
        ("Txid", transaction.txid().to_string()),
        ("Fee", show_amount(fee)),
        (
            "Shielded actions",
            transaction.orchard_bundle.actions().len().to_string(),
        ),
        ("Size", show_size(transaction.canonical_size().unwrap_or(0))),
    ];
    if let Some(withdrawal) = &transaction.withdrawal {
        let main_chain = app.node.chain().main_chain();
        rows.extend([
            ("Withdraws", show_amount(withdrawal.payout)),
            (
                "To scruple address",
                main_chain.format_address(&withdrawal.receiver),
            ),
        ]);
    }
    for (title, value) in rows {
        ui.horizontal(|ui| {
            ui.monospace(format!("{title}: "));
            ui.monospace_selectable_singleline(false, value);
        });
    }
}

impl MemPoolExplorer {
    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        let transactions = get_transactions(app).unwrap_or_default();
        if transactions.is_empty() {
            ui.heading("No transactions in mempool");
            return;
        }
        egui::ScrollArea::both().show(ui, |ui| {
            ui.heading("Transactions");
            egui::Grid::new("transactions")
                .striped(true)
                .show(ui, |ui| {
                    for title in ["txid", "kind", "fee"] {
                        ui.monospace(title);
                    }
                    ui.end_row();
                    for transaction in &transactions {
                        let txid = transaction.txid();
                        ui.selectable_value(
                            &mut self.current,
                            Some(txid),
                            &txid.to_string()[0..8],
                        );
                        ui.monospace(match transaction.withdrawal {
                            Some(_) => "withdrawal",
                            None => "transfer",
                        });
                        let fee = transaction.get_fee().unwrap_or(Amount::ZERO);
                        ui.monospace(show_amount(fee));
                        ui.end_row();
                    }
                });
            if let Some(transaction) = transactions
                .iter()
                .find(|transaction| Some(transaction.txid()) == self.current)
            {
                ui.separator();
                show_transaction(app, transaction, ui);
            }
        });
    }
}
