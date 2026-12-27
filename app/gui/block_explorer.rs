use dark_scruple::{
    consensus::MAX_BODY_SIZE,
    types::{Amount, Block, BlockHash},
};
use dark_scruple_app_rpc_api::{
    node::{RpcClient as _, get_block::RpcClient as _},
    typewit::const_marker::Bool,
};
use eframe::egui;

use crate::app::App;

use super::util::{Task, show_amount, show_size};

#[derive(Default)]
pub struct BlockExplorer {
    /// `None` to follow the tip
    height: Option<u32>,
    /// Height of the shown block, and the tip when it was requested
    requested: Option<(u32, BlockHash)>,
    block: Task<Option<Block>>,
}

fn get_block(app: &App, height: u32) -> anyhow::Result<Option<Block>> {
    let node = &app.client.node;
    let block = node.wait(async {
        match node.client.get_block_hash(height).await? {
            Some(hash) => node.client.get_block(hash, Bool::<false>).await,
            None => Ok(None),
        }
    })?;
    Ok(block)
}

impl BlockExplorer {
    pub fn show(&mut self, app: Option<&App>, ui: &mut egui::Ui) {
        let Some(app) = app else {
            return;
        };
        ui.heading("Block");
        let Some((max_height, tip_hash)) =
            app.status().and_then(|status| status.tip)
        else {
            ui.label("No blocks");
            return;
        };
        let mut height = self.height.unwrap_or(max_height).min(max_height);
        ui.horizontal(|ui| {
            if ui.button("<").clicked() && height > 0 {
                height -= 1;
                self.height = Some(height);
            }
            ui.monospace(format!("{height}"));
            if ui.button(">").clicked() && height < max_height {
                height += 1;
                self.height = Some(height);
            }
            if ui.button("latest").clicked() {
                height = max_height;
                self.height = None;
            }
        });
        let request = (height, tip_hash);
        if self.requested != Some(request) {
            self.requested = Some(request);
            self.block.start(app, move |app| get_block(app, height));
        }
        let Some(Some(block)) = self.block.show(ui) else {
            return;
        };
        let Block { header, body, .. } = block;
        let prev_side_hash = header
            .prev_side_hash
            .map_or_else(|| "none".to_owned(), |hash| hash.to_string());
        let coinbase_value = body.coinbase.value().unwrap_or(Amount::ZERO);
        for (title, value) in [
            ("Block hash", block.hash().to_string()),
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
