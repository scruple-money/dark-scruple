use eframe::egui;
use strum::{EnumIter, IntoEnumIterator};

use crate::app::App;

mod notes;
mod transfer_receive;

use transfer_receive::TransferReceive;

#[derive(Default, EnumIter, Eq, PartialEq, strum::Display)]
enum Tab {
    #[default]
    #[strum(to_string = "Transfer & Receive")]
    TransferReceive,
    #[strum(to_string = "Notes")]
    Notes,
}

pub struct Coins {
    transfer_receive: TransferReceive,
    tab: Tab,
}

impl Coins {
    pub fn new(app: Option<&App>) -> Self {
        Self {
            transfer_receive: TransferReceive::new(app),
            tab: Tab::default(),
        }
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        egui::Panel::top("coins_tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                Tab::iter().for_each(|tab_variant| {
                    let tab_name = tab_variant.to_string();
                    ui.selectable_value(&mut self.tab, tab_variant, tab_name);
                })
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::TransferReceive => self.transfer_receive.show(app, ui),
            Tab::Notes => notes::show(app, ui),
        });
    }
}
