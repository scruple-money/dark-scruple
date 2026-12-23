use eframe::egui;
use thunder_orchard::{
    types::Amount,
    wallet::{Error, NoteOrigin},
};

use crate::{
    app::App,
    gui::util::{UiExt as _, show_amount},
    rpc_server::decode_memo,
};

struct Row {
    height: String,
    origin: &'static str,
    value: Amount,
    memo: String,
}

fn get_rows(app: &App) -> Result<Vec<Row>, Error> {
    let unconfirmed = app.wallet.get_unconfirmed_notes()?;
    let mut confirmed = app.wallet.get_notes()?;
    confirmed.sort_by_key(|note| std::cmp::Reverse(note.height));
    let unconfirmed = unconfirmed.into_iter().map(|note| Row {
        height: "unconfirmed".to_owned(),
        origin: "transaction",
        value: note.note.value(),
        memo: decode_memo(&note.memo).unwrap_or_default(),
    });
    let confirmed = confirmed.into_iter().map(|note| Row {
        height: note.height.to_string(),
        origin: match note.origin {
            NoteOrigin::Coinbase(_) => "coinbase",
            NoteOrigin::Deposit(_) => "deposit",
            NoteOrigin::Transaction(_) => "transaction",
        },
        value: note.note.value(),
        memo: decode_memo(&note.memo).unwrap_or_default(),
    });
    Ok(unconfirmed.chain(confirmed).collect())
}

/// Show the unspent notes of the wallet
pub fn show(app: Option<&App>, ui: &mut egui::Ui) {
    let Some(app) = app else {
        return;
    };
    let rows = match get_rows(app) {
        Ok(rows) => rows,
        Err(err) => {
            ui.monospace_selectable_multiline(format!(
                "{:#}",
                anyhow::Error::from(err)
            ));
            return;
        }
    };
    if rows.is_empty() {
        ui.label("No notes");
        return;
    }
    egui::ScrollArea::both().show(ui, |ui| {
        egui::Grid::new("notes").striped(true).show(ui, |ui| {
            for title in ["height", "origin", "value", "memo"] {
                ui.monospace(title);
            }
            ui.end_row();
            for row in rows {
                ui.monospace(row.height);
                ui.monospace(row.origin);
                ui.monospace(show_amount(row.value));
                ui.monospace(row.memo);
                ui.end_row();
            }
        });
    });
}
