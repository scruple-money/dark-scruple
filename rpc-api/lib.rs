//! RPC API

/// Exported for convenience
pub use typewit;

mod schema;

pub mod open_api {
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;

    use crate::schema;

    #[open_api]
    #[rpc(client, server)]
    pub trait Rpc {
        /// Get OpenAPI schema
        #[open_api_method(output_schema(PartialSchema = "schema::OpenApi"))]
        #[method(name = "openapi_schema")]
        async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi>;
    }
}

pub mod node {
    use dark_scruple_types::{
        BlockHash, MainBlockHash, PendingWithdrawal, Transaction, Txid,
        Withdrawal,
        net::{Peer, PeerAddress, PeerConnectionStatus},
    };
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;
    use serde::{Deserialize, Serialize};
    use typewit::const_marker::Bool;
    use utoipa::ToSchema;

    use crate::{open_api, schema};

    #[open_api]
    #[rpc(client, server, server_bounds(Self: open_api::RpcServer))]
    pub trait PrivateRpc {
        /// Connect to a peer
        #[method(name = "connect_peer")]
        async fn connect_peer(&self, addr: PeerAddress) -> RpcResult<()>;

        /// Delete peer from known_peers DB.
        /// Connections to the peer are not terminated.
        #[method(name = "forget_peer")]
        async fn forget_peer(&self, addr: PeerAddress) -> RpcResult<()>;

        /// Invalidate a block, potentially re-orging to a valid ancestor of
        /// the current tip.
        #[method(name = "invalidate_block")]
        async fn invalidate_block(
            &self,
            block_hash: BlockHash,
        ) -> RpcResult<()>;

        /// Remove a tx from the mempool
        #[method(name = "remove_from_mempool")]
        async fn remove_from_mempool(&self, txid: Txid) -> RpcResult<()>;

        /// Stop the node
        #[method(name = "stop")]
        async fn stop(&self);
    }

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct TransactionVerbose {
        #[serde(flatten)]
        pub tx: Transaction,
        #[serde(with = "const_hex")]
        pub canonical_bytes: Vec<u8>,
    }

    pub mod get_block {
        use dark_scruple_types::{AuxProof, Coinbase, Header};
        use jsonrpsee::{core::RpcResult, proc_macros::rpc};
        use serde::{Deserialize, Serialize, de::DeserializeOwned};
        use utoipa::ToSchema;

        use crate::node::TransactionVerbose;

        #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
        pub struct BodyVerbose {
            pub coinbase: Coinbase,
            pub transactions: Vec<TransactionVerbose>,
        }

        #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
        pub struct BlockVerbose {
            pub header: Header,
            pub aux_proof: AuxProof,
            pub body: BodyVerbose,
        }

        pub mod verbosity {
            use dark_scruple_types::Block;
            use serde::{Serialize, de::DeserializeOwned};
            use typewit::const_marker::Bool;

            use crate::node::get_block::BlockVerbose;

            mod private {
                pub trait Sealed {}
            }

            pub trait Verbosity: Serialize + private::Sealed {
                type Response: DeserializeOwned + Serialize;
            }

            impl<const B: bool> private::Sealed for Bool<B> {}

            impl Verbosity for Bool<true> {
                type Response = BlockVerbose;
            }

            impl Verbosity for Bool<false> {
                type Response = Block;
            }

            impl private::Sealed for Option<Bool<false>> {}

            impl Verbosity for Option<Bool<false>> {
                type Response = <Bool<false> as Verbosity>::Response;
            }
        }
        pub use verbosity::Verbosity;

        #[rpc(client, server, server_bounds(
            V: DeserializeOwned + Verbosity,
            <V as Verbosity>::Response: Clone + 'static,
        ))]
        pub trait Rpc<V>
        where
            V: Verbosity,
        {
            /// Get the block with specified block hash, if it exists
            #[method(name = "get_block")]
            async fn get_block(
                &self,
                block_hash: dark_scruple_types::BlockHash,
                verbose: V,
            ) -> RpcResult<Option<V::Response>>;
        }

        pub mod untyped {
            use dark_scruple_types::{
                AuxProof, Block, BlockHash, Body, Coinbase, Header,
                MainBlockHash, MainRef, MerkleRoot, Transaction, Withdrawal,
            };
            use jsonrpsee::{
                core::{RpcResult, async_trait},
                proc_macros::rpc,
            };
            use l2l_openapi::open_api;
            use serde::Serialize;
            use typewit::const_marker::Bool;
            use utoipa::ToSchema;

            use crate::node::{
                TransactionVerbose,
                get_block::{BlockVerbose, BodyVerbose, RpcServer as GetBlock},
            };

            mod private {
                pub trait Sealed {}
            }

            impl<S> private::Sealed for S where
                S: GetBlock<Bool<false>> + GetBlock<Bool<true>>
            {
            }

            #[derive(Clone, Serialize, ToSchema)]
            #[serde(untagged)]
            pub enum Response {
                NonVerbose(Block),
                Verbose(BlockVerbose),
            }

            /// This trait exists only as a bound, and should not be implemented
            /// manually
            #[open_api(ref_schemas[
                AuxProof, Block, BlockHash, BlockVerbose, Body, BodyVerbose,
                Coinbase, Header, MainBlockHash, MainRef, MerkleRoot,
                Transaction, TransactionVerbose, Withdrawal,
            ])]
            #[rpc(server, server_bounds(Self: private::Sealed))]
            pub trait Rpc {
                /// Get the block with specified block hash, if it exists
                #[method(name = "get_block")]
                async fn get_block(
                    &self,
                    block_hash: dark_scruple_types::BlockHash,
                    verbose: Option<bool>,
                ) -> RpcResult<Option<Response>>;
            }

            #[async_trait]
            impl<S> RpcServer for S
            where
                S: GetBlock<Bool<false>> + GetBlock<Bool<true>>,
            {
                async fn get_block(
                    &self,
                    block_hash: dark_scruple_types::BlockHash,
                    verbose: Option<bool>,
                ) -> RpcResult<Option<Response>> {
                    match verbose {
                        Some(true) => {
                            <Self as GetBlock<Bool<true>>>::get_block(
                                self,
                                block_hash,
                                Bool::<true>,
                            )
                            .await
                            .map(|res| res.map(Response::Verbose))
                        }
                        Some(false) | None => {
                            <Self as GetBlock<Bool<false>>>::get_block(
                                self,
                                block_hash,
                                Bool::<false>,
                            )
                            .await
                            .map(|res| res.map(Response::NonVerbose))
                        }
                    }
                }
            }
        }
        pub use untyped::RpcDoc;
    }

    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct GetTransactionResponse {
        pub tx: Transaction,
        /// Block hash, if in the active chain
        pub block_hash: Option<BlockHash>,
    }

    /// Withdrawals that scruple can pay together
    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct WithdrawalBundle {
        /// Identifies the bundle in scruple's votes
        pub id: String,
        pub total_grains: u64,
        pub withdrawals: Vec<Withdrawal>,
    }

    #[open_api(
        merge_apis[get_block::RpcDoc],
        ref_schemas[
            BlockHash, MainBlockHash, PeerConnectionStatus,
            Transaction, Txid, Withdrawal, schema::SocketAddr,
        ],
    )]
    #[rpc(
        client,
        client_bounds(
            Self:
                get_block::RpcClient<Bool<false>>
                + get_block::RpcClient<Bool<true>>
        ),
        server,
        server_bounds(
            Self: open_api::RpcServer + get_block::untyped::RpcServer,
        ),
    )]
    pub trait Rpc {
        /// Get the hash of scruple's best block
        #[method(name = "get_best_mainchain_block_hash")]
        async fn get_best_mainchain_block_hash(
            &self,
        ) -> RpcResult<MainBlockHash>;

        /// Get the best sidechain block hash known by Dark Scruple
        #[open_api_method(output_schema(
            PartialSchema = "schema::Optional<dark_scruple_types::BlockHash>"
        ))]
        #[method(name = "get_best_sidechain_block_hash")]
        async fn get_best_sidechain_block_hash(
            &self,
        ) -> RpcResult<Option<dark_scruple_types::BlockHash>>;

        /// Get the block hash at the specified height in the active chain,
        /// if it exists
        #[open_api_method(output_schema(
            PartialSchema = "schema::Optional<dark_scruple_types::BlockHash>"
        ))]
        #[method(name = "get_block_hash")]
        async fn get_block_hash(
            &self,
            height: u32,
        ) -> RpcResult<Option<dark_scruple_types::BlockHash>>;

        /// Get transaction by txid
        #[method(name = "get_transaction")]
        async fn get_transaction(
            &self,
            txid: Txid,
        ) -> RpcResult<Option<GetTransactionResponse>>;

        /// Get the current block count
        #[method(name = "getblockcount")]
        async fn getblockcount(&self) -> RpcResult<u32>;

        /// List peers
        #[method(name = "list_peers")]
        async fn list_peers(&self) -> RpcResult<Vec<Peer>>;

        /// Get the bundle of withdrawals that should be proposed to scruple
        /// next, if there is anything to withdraw
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "next_withdrawal_bundle")]
        async fn next_withdrawal_bundle(
            &self,
        ) -> RpcResult<Option<WithdrawalBundle>>;

        /// List withdrawals that scruple did not pay yet, oldest first
        #[method(name = "pending_withdrawals")]
        async fn pending_withdrawals(
            &self,
        ) -> RpcResult<Vec<PendingWithdrawal>>;

        /// Get total value of the unspent notes, in grains
        #[method(name = "sidechain_wealth")]
        async fn sidechain_wealth(&self) -> RpcResult<u64>;

        /// Verify and broadcast a transaction
        #[method(name = "submit_transaction")]
        async fn submit_transaction(
            &self,
            transaction: Transaction,
        ) -> RpcResult<Txid>;
    }
}

pub mod wallet {
    use dark_scruple_types::{
        DepositAddress, ScrupleAddress, ShieldedAddress, Txid,
        wallet::{Balance, ScrupleOutput},
    };
    use jsonrpsee::{core::RpcResult, proc_macros::rpc};
    use l2l_openapi::open_api;
    use serde::{Deserialize, Serialize};
    use utoipa::ToSchema;

    use crate::open_api;

    /// Where a note comes from
    #[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum NoteOrigin {
        Coinbase,
        Deposit,
        Transaction,
    }

    /// Shielded note that belongs to the wallet
    #[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
    pub struct WalletNote {
        /// `None` if the note was not paid to an address, but deposited
        pub address: Option<ShieldedAddress>,
        /// `None` if unconfirmed
        pub height: Option<u32>,
        /// UTF-8 memo, if there is one
        pub memo: Option<String>,
        pub origin: NoteOrigin,
        pub txid: Option<Txid>,
        pub value_grains: u64,
    }

    #[open_api(ref_schemas[
        NoteOrigin, ShieldedAddress, Txid,
    ])]
    #[rpc(client, server, server_bounds(Self: open_api::RpcServer))]
    pub trait Rpc {
        /// Tell scruple miners about a confirmed deposit or proposal output,
        /// so that they sweep it. Returns the scruple txid of the
        /// announcement.
        #[method(name = "announce_scruple_output")]
        async fn announce_scruple_output(
            &self,
            fake_keys: Vec<String>,
            refund_key: Option<String>,
        ) -> RpcResult<String>;

        /// Get balance in grains
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "balance")]
        async fn balance(&self) -> RpcResult<Balance>;

        /// Get the scruple address to pay in order to deposit to a deposit
        /// address of this chain. The refund key is a scruple public key that
        /// can take back a deposit that miners do not sweep.
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "create_deposit_output")]
        async fn create_deposit_output(
            &self,
            address: DepositAddress,
            refund_key: Option<String>,
        ) -> RpcResult<ScrupleOutput>;

        /// Replace an unconfirmed transaction of the wallet by one that does
        /// the same, but pays a higher fee
        #[method(name = "bump_fee")]
        async fn bump_fee(
            &self,
            txid: Txid,
            fee_grains: u64,
        ) -> RpcResult<Txid>;

        /// Replace an unconfirmed transaction of the wallet by one that returns
        /// the funds to the wallet. Any fee that is enough to be relayed can
        /// cancel a withdrawal while another bundle is waiting to be paid.
        /// Otherwise, the fee must be higher than that of the transaction.
        #[method(name = "cancel_transaction")]
        async fn cancel_transaction(
            &self,
            txid: Txid,
            fee_grains: u64,
        ) -> RpcResult<Txid>;

        /// Get the scruple address to pay in order to propose the next bundle
        /// of withdrawals. Scruple returns the proposal bond when it pays the
        /// bundle, if a refund key is specified.
        #[open_api_method(output_schema(ToSchema))]
        #[method(name = "create_proposal_output")]
        async fn create_proposal_output(
            &self,
            refund_key: Option<String>,
        ) -> RpcResult<Option<ScrupleOutput>>;

        /// Transfer funds to the specified address
        #[method(name = "create_transfer")]
        async fn create_transfer(
            &self,
            dest: ShieldedAddress,
            value_grains: u64,
            fee_grains: u64,
            memo: Option<String>,
        ) -> RpcResult<Txid>;

        /// Burn funds in order to withdraw them to a scruple address.
        /// The address and the amount are public.
        #[method(name = "create_withdrawal")]
        async fn create_withdrawal(
            &self,
            scruple_address: ScrupleAddress,
            amount_grains: u64,
            fee_grains: u64,
        ) -> RpcResult<Txid>;

        /// Generate a mnemonic seed phrase
        #[method(name = "generate_mnemonic")]
        async fn generate_mnemonic(&self) -> RpcResult<String>;

        /// Get the deposit addresses that were given out, oldest first
        #[method(name = "get_deposit_addresses")]
        async fn get_deposit_addresses(&self)
        -> RpcResult<Vec<DepositAddress>>;

        /// Get a new address
        #[method(name = "get_new_address")]
        async fn get_new_address(&self) -> RpcResult<ShieldedAddress>;

        /// Get a new address for a deposit from scruple. The address and the
        /// amount of a deposit are public, so each address should be used only
        /// once.
        #[method(name = "get_new_deposit_address")]
        async fn get_new_deposit_address(&self) -> RpcResult<DepositAddress>;

        /// Get wallet addresses, oldest first
        #[method(name = "get_wallet_addresses")]
        async fn get_wallet_addresses(&self)
        -> RpcResult<Vec<ShieldedAddress>>;

        /// Get the confirmed unspent notes of the wallet
        #[method(name = "get_wallet_notes")]
        async fn get_wallet_notes(&self) -> RpcResult<Vec<WalletNote>>;

        /// Get the notes that unconfirmed transactions pay to the wallet
        #[method(name = "get_wallet_notes_unconfirmed")]
        async fn get_wallet_notes_unconfirmed(
            &self,
        ) -> RpcResult<Vec<WalletNote>>;

        /// Start or stop merge-mining
        #[method(name = "set_mining")]
        async fn set_mining(&self, enabled: bool) -> RpcResult<()>;

        /// Set the wallet seed from a mnemonic seed phrase
        #[method(name = "set_seed_from_mnemonic")]
        async fn set_seed_from_mnemonic(
            &self,
            mnemonic: String,
        ) -> RpcResult<()>;
    }
}

#[cfg(test)]
mod test;
