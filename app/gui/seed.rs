use eframe::egui;

use crate::{app::App, gui::util::Task};

#[derive(Default)]
pub struct SetSeed {
    seed: String,
    task: Task<()>,
}

impl SetSeed {
    pub fn show(&mut self, app: &App, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let seed_edit = egui::TextEdit::singleline(&mut self.seed)
                .hint_text("seed")
                .clip_text(false);
            ui.add(seed_edit);
            if ui.button("generate").clicked() {
                let mnemonic = bip39::Mnemonic::new(
                    bip39::MnemonicType::Words12,
                    bip39::Language::English,
                );
                self.seed = mnemonic.phrase().into();
            }
        });
        let mnemonic =
            bip39::Mnemonic::from_phrase(&self.seed, bip39::Language::English);
        if ui
            .add_enabled(
                mnemonic.is_ok() && !self.task.is_running(),
                egui::Button::new("set"),
            )
            .clicked()
        {
            // Finding the notes of the wallet may take a while
            let seed = self.seed.clone();
            self.task.start(app, move |app| {
                app.client.wallet.set_seed_from_mnemonic(&seed)?;
                Ok(app.client.sync()?)
            });
        }
        let _: Option<&()> = self.task.show(ui);
    }
}
