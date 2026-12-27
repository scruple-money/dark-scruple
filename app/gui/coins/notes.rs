use dark_scruple::{
    types::Amount,
    wallet::{Error, NoteOrigin},
};
use eframe::egui;

use crate::{
    app::App,
    gui::util::{UiExt as _, show_amount},
};

struct Row {
    height: String,
    origin: &'static str,
    value: Amount,
}

fn get_rows(app: &App) -> Result<Vec<Row>, Error> {
    let unconfirmed = app.client.wallet.get_unconfirmed_notes()?;
    let mut confirmed = app.client.wallet.get_notes()?;
    confirmed.sort_by_key(|note| std::cmp::Reverse(note.height));
    let unconfirmed = unconfirmed.into_iter().map(|note| Row {
        height: "unconfirmed".to_owned(),
        origin: "transaction",
        value: note.note.value(),
    });
    let confirmed = confirmed.into_iter().map(|note| Row {
        height: note.height.to_string(),
        origin: match note.origin {
            NoteOrigin::Coinbase(_) => "coinbase",
            NoteOrigin::Deposit(_) => "deposit",
            NoteOrigin::Transaction(_) => "transaction",
        },
        value: note.note.value(),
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
            for title in ["height", "origin", "value"] {
                ui.monospace(title);
            }
            ui.end_row();
            for row in rows {
                ui.monospace(row.height);
                ui.monospace(row.origin);
                ui.monospace(show_amount(row.value));
                ui.end_row();
            }
        });
    });
}
