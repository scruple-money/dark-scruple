use eframe::egui;

use crate::app::App;

/// Show the tip, and a switch for mining
pub fn show(app: Option<&App>, ui: &mut egui::Ui) {
    let Some(app) = app else {
        return;
    };
    let tip = app.node.try_get_tip().ok().flatten();
    ui.label("Block height: ");
    ui.monospace(
        tip.as_ref()
            .map_or_else(|| "none".to_owned(), |tip| tip.height.to_string()),
    );
    if let Some(tip) = tip {
        ui.label("Best hash: ");
        ui.monospace(format!("{}...", &tip.hash.to_string()[0..8]));
    }
    let mut mining = app.is_mining();
    if ui.checkbox(&mut mining, "Mine").changed() {
        app.set_mining(mining);
    }
}
