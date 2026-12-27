use eframe::egui;

use crate::app::App;

/// Show the tip of the node
pub fn show(app: Option<&App>, ui: &mut egui::Ui) {
    let Some(app) = app else {
        return;
    };
    let Some(status) = app.status() else {
        ui.label("Connecting to the node");
        return;
    };
    ui.label("Block height: ");
    match status.tip {
        Some((height, hash)) => {
            ui.monospace(height.to_string());
            ui.label("Best hash: ");
            ui.monospace(format!("{}...", &hash.to_string()[0..8]));
        }
        None => {
            ui.monospace("none");
        }
    }
}
