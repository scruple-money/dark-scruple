//! Deposits from scruple, and withdrawals to scruple

use eframe::egui;
use strum::{EnumIter, IntoEnumIterator};

use crate::app::App;

mod deposit;
mod info;
mod withdraw;

use deposit::Deposit;
use info::Info;
use withdraw::Withdraw;

#[derive(Default, EnumIter, Eq, PartialEq, strum::Display)]
enum Tab {
    #[default]
    #[strum(to_string = "Deposit")]
    Deposit,
    #[strum(to_string = "Withdraw")]
    Withdraw,
    #[strum(to_string = "Info")]
    Info,
}

#[derive(Default)]
pub struct ParentChain {
    deposit: Deposit,
    info: Info,
    tab: Tab,
    withdraw: Withdraw,
}

impl ParentChain {
    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        egui::Panel::top("parent_chain_tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                Tab::iter().for_each(|tab_variant| {
                    let tab_name = tab_variant.to_string();
                    ui.selectable_value(&mut self.tab, tab_variant, tab_name);
                })
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Deposit => self.deposit.show(app, ui),
            Tab::Withdraw => self.withdraw.show(app, ui),
            Tab::Info => self.info.show(app, ui),
        });
    }
}
