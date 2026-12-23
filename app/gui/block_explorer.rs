use eframe::egui;
use thunder_orchard::{
    archive,
    consensus::MAX_BODY_SIZE,
    types::{Amount, Block},
};

use crate::app::App;

use super::util::{show_amount, show_size};

pub struct BlockExplorer {
    height: u32,
    /// Avoids reading the block for each frame
    block: Option<Block>,
}

fn get_block(app: &App, height: u32) -> Result<Option<Block>, archive::Error> {
    let chain = app.node.chain();
    let rotxn = chain.env().read_txn()?;
    match chain.state().try_get_block_hash(&rotxn, height) {
        Ok(Some(hash)) => chain.archive().try_get_block(&rotxn, hash),
        Ok(None) | Err(_) => Ok(None),
    }
}

impl BlockExplorer {
    pub fn new(height: u32) -> Self {
        Self {
            height,
            block: None,
        }
    }

    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        let max_height = app.node.try_get_height().ok().flatten().unwrap_or(0);
        ui.heading("Block");
        ui.horizontal(|ui| {
            if ui.button("<").clicked() && self.height > 0 {
                self.height -= 1;
            }
            ui.monospace(format!("{}", self.height));
            if ui.button(">").clicked() && self.height < max_height {
                self.height += 1;
            }
            if ui.button("latest").clicked() {
                self.height = max_height;
            }
        });
        let is_current = self.block.as_ref().is_some_and(|block| {
            let chain = app.node.chain();
            block.header.height == self.height
                && chain
                    .env()
                    .read_txn()
                    .ok()
                    .and_then(|rotxn| {
                        chain
                            .state()
                            .is_active(
                                &rotxn,
                                &block.header,
                                block.header.hash(),
                            )
                            .ok()
                    })
                    .unwrap_or(false)
        });
        if !is_current {
            self.block = get_block(app, self.height).ok().flatten();
        }
        let Some(Block { header, body, .. }) = &self.block else {
            return;
        };
        let prev_side_hash = header
            .prev_side_hash
            .map_or_else(|| "none".to_owned(), |hash| hash.to_string());
        let coinbase_value = body.coinbase.value().unwrap_or(Amount::ZERO);
        for (title, value) in [
            ("Block hash", header.hash().to_string()),
            ("Prev side", prev_side_hash),
            ("Scruple block", header.main_ref.hash.to_string()),
            ("Scruple height", header.main_ref.height.to_string()),
            ("Merkle root", header.merkle_root.to_string()),
            ("Num transactions", body.transactions.len().to_string()),
            ("Coinbase value", show_amount(coinbase_value)),
            ("Body size", show_size(body.canonical_size().unwrap_or(0))),
            ("Body size limit", show_size(MAX_BODY_SIZE)),
        ] {
            ui.monospace(format!("{:<18}{value}", format!("{title}:")));
        }
    }
}
