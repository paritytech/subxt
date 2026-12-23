// Copyright 2019-2026 Parity Technologies (UK) Ltd.
// This file is dual-licensed as Apache-2.0 or GPL-3.0.
// see LICENSE for license details.

//! This module exposes a backend implementation which will lookup the methods available
//! to it from the RPC client and call methods accordingly.

use crate::backend::chain_head::ChainHeadBackendDriver;
use crate::backend::{
    Backend, BlockRef, StorageResponse, StreamOfResults, TransactionStatus,
    archive::ArchiveBackend, chain_head::ChainHeadBackend, legacy::LegacyBackend,
};
use crate::config::{Config, HashFor};
use crate::error::{BackendError, CombinedBackendError};
use async_trait::async_trait;
use futures::Stream;
use futures::StreamExt;
use futures::future::Either;
use std::task::Poll;
use subxt_rpcs::RpcClient;

/// A builder to  configure and build a [`CombinedBackend`].
#[derive(Debug)]
pub struct CombinedBackendBuilder<T: Config> {
    archive: BackendChoice<ArchiveBackend<T>>,
    chainhead: BackendChoice<ChainHeadBackend<T>>,
    legacy: BackendChoice<LegacyBackend<T>>,
}

#[derive(Debug)]
enum BackendChoice<V> {
    /// A backend to use has been explicitly provided.
    Use(V),
    /// This backend should not be used.
    DontUse,
    /// Use the default instantiation of this backend.
    UseDefault,
}

impl<V> BackendChoice<V> {
    fn use_with_default<F: FnOnce() -> V>(self, default: F) -> Option<V> {
        match self {
            BackendChoice::DontUse => None,
            BackendChoice::Use(b) => Some(b),
            BackendChoice::UseDefault => Some(default()),
        }
    }
}

impl<T: Config> Default for CombinedBackendBuilder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Config> CombinedBackendBuilder<T> {
    /// Create a new [`CombinedBackendBuilder`].
    pub fn new() -> Self {
        CombinedBackendBuilder {
            archive: BackendChoice::UseDefault,
            chainhead: BackendChoice::UseDefault,
            legacy: BackendChoice::UseDefault,
        }
    }

    /// Use the given [`ArchiveBackend`] where applicable.
    pub fn with_archive_backend(mut self, backend: ArchiveBackend<T>) -> Self {
        self.archive = BackendChoice::Use(backend);
        self
    }

    /// Use the given [`ChainHeadBackend`] where applicable.
    pub fn with_chainhead_backend(mut self, backend: ChainHeadBackend<T>) -> Self {
        self.chainhead = BackendChoice::Use(backend);
        self
    }

    /// Use the given [`LegacyBackend`] where applicable.
    pub fn with_legacy_backend(mut self, backend: LegacyBackend<T>) -> Self {
        self.legacy = BackendChoice::Use(backend);
        self
    }

    /// Don't use any default backends; only use what is explicitly configured via
    /// [`CombinedBackendBuilder::with_archive_backend`],
    /// [`CombinedBackendBuilder::with_chainhead_backend`] and
    /// [`CombinedBackendBuilder::with_legacy_backend`].
    pub fn no_default_backends(mut self) -> Self {
        if matches!(self.legacy, BackendChoice::UseDefault) {
            self.legacy = BackendChoice::DontUse;
        }
        if matches!(self.archive, BackendChoice::UseDefault) {
            self.archive = BackendChoice::DontUse;
        }
        if matches!(self.chainhead, BackendChoice::UseDefault) {
            self.chainhead = BackendChoice::DontUse;
        }
        self
    }

    /// A low-level API to build the backend and driver which requires polling the driver for the backend
    /// to make progress.
    ///
    /// This is useful if you want to manage the driver yourself, for example if you want to run it in on
    /// a specific runtime.
    ///
    /// If you just want to run the driver in the background until completion in on the default runtime,
    /// use [`CombinedBackendBuilder::build_with_background_driver`] instead.
    pub async fn build(
        self,
        rpc_client: impl Into<RpcClient>,
    ) -> Result<(CombinedBackend<T>, CombinedBackendDriver<T>), CombinedBackendError> {
        let rpc_client = rpc_client.into();

        // What does the thing wer're talking to actually know about?
        #[derive(serde::Deserialize)]
        struct Methods {
            methods: Vec<String>,
        }
        let methods: Methods = rpc_client
            .request("rpc_methods", subxt_rpcs::rpc_params![])
            .await
            .map_err(CombinedBackendError::CouldNotObtainRpcMethodList)?;
        let methods = methods.methods;

        let has_archive_methods = methods.iter().any(|m| m.starts_with("archive_v1_"));
        let has_chainhead_methods = methods.iter().any(|m| m.starts_with("chainHead_v1_"));

        let mut combined_driver = CombinedBackendDriver {
            chainhead_driver: None,
        };

        let archive = if has_archive_methods {
            self.archive
                .use_with_default(|| ArchiveBackend::new(rpc_client.clone()))
        } else {
            None
        };

        let chainhead = if has_chainhead_methods {
            self.chainhead.use_with_default(|| {
                let (chainhead, chainhead_driver) =
                    ChainHeadBackend::builder().build(rpc_client.clone());
                combined_driver.chainhead_driver = Some(chainhead_driver);
                chainhead
            })
        } else {
            None
        };

        let legacy = self
            .legacy
            .use_with_default(|| LegacyBackend::builder().build(rpc_client.clone()));

        let combined = CombinedBackend {
            archive,
            chainhead,
            legacy,
        };

        Ok((combined, combined_driver))
    }

    /// An API to build the backend and driver which will run in the background until completion
    /// on the default runtime.
    ///
    /// - On non-wasm targets, this will spawn the driver on `tokio`.
    /// - On wasm targets, this will spawn the driver on `wasm-bindgen-futures`.
    #[cfg(feature = "runtime")]
    pub async fn build_with_background_driver(
        self,
        client: impl Into<RpcClient>,
    ) -> Result<CombinedBackend<T>, CombinedBackendError> {
        let (mut backend, mut driver) = self.build(client).await?;
        let (shutdown_tx, mut shutdown_rx) = futures::channel::mpsc::unbounded();
        if let Some(chainhead) = backend.chainhead.as_mut() {
            chainhead.set_background_driver_shutdown(shutdown_tx);
        }

        super::utils::spawn(async move {
            // Poll the driver until it finishes, or stop when the backend is dropped.
            loop {
                let next = driver.next();
                let shutdown = shutdown_rx.next();
                futures::pin_mut!(next);
                futures::pin_mut!(shutdown);
                match futures::future::select(next, shutdown).await {
                    Either::Left((Some(res), _)) => {
                        if let Err(err) = res {
                            tracing::debug!(target: "subxt", "chainHead backend error={err}");
                        }
                    }
                    Either::Left((None, _)) | Either::Right(_) => break,
                }
            }

            tracing::debug!(target: "subxt", "combined backend was closed");
        });

        Ok(backend)
    }
}

/// Driver for the [`CombinedBackend`]. This needs to be polled to ensure
/// that the [`CombinedBackend`] can make progress. It does not need polling
/// if [`CombinedBackendDriver::needs_polling`] returns `false`.
#[derive(Debug)]
pub struct CombinedBackendDriver<T: Config> {
    chainhead_driver: Option<ChainHeadBackendDriver<T>>,
}

impl<T: Config> CombinedBackendDriver<T> {
    /// this returns true if this [`CombinedBackendDriver`] needs polling in
    /// order to drive the [`CombinedBackend`], and false if it does not.
    pub fn needs_polling(&self) -> bool {
        self.chainhead_driver.is_some()
    }
}

impl<T: Config> Stream for CombinedBackendDriver<T> {
    type Item = <ChainHeadBackendDriver<T> as Stream>::Item;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match &mut self.chainhead_driver {
            Some(driver) => driver.poll_next_unpin(cx),
            None => Poll::Ready(None),
        }
    }
}

/// A combined backend. This selects which RPC calls to use based on the `rpc_methods`
/// available from the given RPC client we're given.
#[derive(Debug)]
pub struct CombinedBackend<T: Config> {
    archive: Option<ArchiveBackend<T>>,
    chainhead: Option<ChainHeadBackend<T>>,
    legacy: Option<LegacyBackend<T>>,
}

impl<T: Config> CombinedBackend<T> {
    /// Configure and construct a [`CombinedBackend`].
    pub fn builder() -> CombinedBackendBuilder<T> {
        CombinedBackendBuilder::new()
    }

    fn archive(&self) -> Option<&dyn Backend<T>> {
        self.archive.as_ref().map(|a| {
            let a: &dyn Backend<T> = a;
            a
        })
    }

    fn chainhead(&self) -> Option<&dyn Backend<T>> {
        self.chainhead.as_ref().map(|a| {
            let a: &dyn Backend<T> = a;
            a
        })
    }

    fn legacy(&self) -> Option<&dyn Backend<T>> {
        self.legacy.as_ref().map(|a| {
            let a: &dyn Backend<T> = a;
            a
        })
    }
}

impl<T: Config> super::sealed::Sealed for CombinedBackend<T> {}

// Our default behaviour:
// - Try the archive backend first if it's available. Why? It has all block headers/bodies
//   etc so it's mroe likely to succeed than chainHead backend and give back things that won't
//   expire.
// - If archive calls aren't available, fall back to the chainHead backend. Blocks given back
//   by this are more likely to expire.
// - If neither exists / works, we fall back to the legacy methods. These have some limits on
//   what is available (often fewer limits than chainHead though) but tend to do the job. We'd
//   rather not use these as they are old and should go away, but until then they are a good
//   fallback.
#[async_trait]
impl<T: Config> Backend<T> for CombinedBackend<T> {
    async fn storage_fetch_values(
        &self,
        keys: Vec<Vec<u8>>,
        at: HashFor<T>,
    ) -> Result<StreamOfResults<StorageResponse>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.storage_fetch_values(keys.clone(), at).await,
        )
        .await
    }

    async fn storage_fetch_descendant_keys(
        &self,
        key: Vec<u8>,
        at: HashFor<T>,
    ) -> Result<StreamOfResults<Vec<u8>>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.storage_fetch_descendant_keys(key.clone(), at).await,
        )
        .await
    }

    async fn storage_fetch_descendant_values(
        &self,
        key: Vec<u8>,
        at: HashFor<T>,
    ) -> Result<StreamOfResults<StorageResponse>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.storage_fetch_descendant_values(key.clone(), at).await,
        )
        .await
    }

    async fn genesis_hash(&self) -> Result<HashFor<T>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.genesis_hash().await,
        )
        .await
    }

    async fn block_number_to_hash(
        &self,
        number: u64,
    ) -> Result<Option<BlockRef<HashFor<T>>>, BackendError> {
        try_backends(
            &[
                self.archive(),
                self.legacy(),
                // chainHead last as it cannot handle this request and will fail, so it's here
                // just to hand back a more relevant error in case the above two backends aren't
                // enabled or have some issue.
                self.chainhead(),
            ],
            async |b: &dyn Backend<T>| b.block_number_to_hash(number).await,
        )
        .await
    }

    async fn block_header(&self, at: HashFor<T>) -> Result<Option<T::Header>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.block_header(at).await,
        )
        .await
    }

    async fn block_body(&self, at: HashFor<T>) -> Result<Option<Vec<Vec<u8>>>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.block_body(at).await,
        )
        .await
    }

    async fn latest_finalized_block_ref(&self) -> Result<BlockRef<HashFor<T>>, BackendError> {
        try_backends(
            &[
                // Prioritize chainHead backend since it's streaming these things; save another call.
                self.chainhead(),
                self.archive(),
                self.legacy(),
            ],
            async |b: &dyn Backend<T>| b.latest_finalized_block_ref().await,
        )
        .await
    }

    async fn stream_all_block_headers(
        &self,
        hasher: T::Hasher,
    ) -> Result<StreamOfResults<(T::Header, BlockRef<HashFor<T>>)>, BackendError> {
        try_backends(
            &[
                // Ignore archive backend; it doesn't support this.
                self.chainhead(),
                self.legacy(),
            ],
            async |b: &dyn Backend<T>| b.stream_all_block_headers(hasher.clone()).await,
        )
        .await
    }

    async fn stream_best_block_headers(
        &self,
        hasher: T::Hasher,
    ) -> Result<StreamOfResults<(T::Header, BlockRef<HashFor<T>>)>, BackendError> {
        try_backends(
            &[
                // Ignore archive backend; it doesn't support this.
                self.chainhead(),
                self.legacy(),
            ],
            async |b: &dyn Backend<T>| b.stream_best_block_headers(hasher.clone()).await,
        )
        .await
    }

    async fn stream_finalized_block_headers(
        &self,
        hasher: T::Hasher,
    ) -> Result<StreamOfResults<(T::Header, BlockRef<HashFor<T>>)>, BackendError> {
        try_backends(
            &[
                // Ignore archive backend; it doesn't support this.
                self.chainhead(),
                self.legacy(),
            ],
            async |b: &dyn Backend<T>| b.stream_finalized_block_headers(hasher.clone()).await,
        )
        .await
    }

    async fn submit_transaction(
        &self,
        extrinsic: &[u8],
    ) -> Result<StreamOfResults<TransactionStatus<HashFor<T>>>, BackendError> {
        try_backends(
            &[
                // chainHead first as it does the same as the archive backend, but with better
                // guarantees around the block handed back being pinned & ready to access.
                self.chainhead(),
                self.legacy(),
                // archive last just in case chainHead & legacy fail or aren't provided for some
                // reason.
                self.archive(),
            ],
            async |b: &dyn Backend<T>| b.submit_transaction(extrinsic).await,
        )
        .await
    }

    async fn call(
        &self,
        method: &str,
        call_parameters: Option<&[u8]>,
        at: HashFor<T>,
    ) -> Result<Vec<u8>, BackendError> {
        try_backends(
            &[self.archive(), self.chainhead(), self.legacy()],
            async |b: &dyn Backend<T>| b.call(method, call_parameters, at).await,
        )
        .await
    }
}

/// Call one backend after the other in the list until we get a successful result back.
async fn try_backends<'s, 'b, T, Func, Fut, O>(
    backends: &'s [Option<&'b dyn Backend<T>>],
    mut f: Func,
) -> Result<O, BackendError>
where
    'b: 's,
    T: Config,
    Func: FnMut(&'b dyn Backend<T>) -> Fut,
    Fut: Future<Output = Result<O, BackendError>> + 'b,
{
    static NO_AVAILABLE_BACKEND: &str =
        "None of the configured backends are capable of handling this request";
    let mut err = BackendError::other(NO_AVAILABLE_BACKEND);

    for backend in backends.iter().filter_map(|b| *b) {
        match f(backend).await {
            Ok(res) => return Ok(res),
            Err(e) => err = e,
        }
    }

    Err(err)
}

#[cfg(test)]
mod tests {
    use crate::{OnlineClient, SubstrateConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use subxt_rpcs::client::MockRpcClient;
    use subxt_rpcs::client::mock_rpc_client::Json;

    type FollowSender = tokio::sync::mpsc::UnboundedSender<Json<serde_json::Value>>;

    fn mock_rpc() -> (
        MockRpcClient,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<FollowSender>>>,
    ) {
        let follow_started = Arc::new(AtomicUsize::new(0));
        let started = follow_started.clone();
        let follow_senders: Arc<Mutex<Vec<FollowSender>>> = Arc::new(Mutex::new(Vec::new()));
        let senders = follow_senders.clone();
        let mock = MockRpcClient::builder()
            .method_handler("rpc_methods", |_params| async {
                Ok::<_, subxt_rpcs::Error>(Json(serde_json::json!({
                    "methods": [
                        "chainHead_v1_follow",
                        "chainHead_v1_unpin",
                        "chainSpec_v1_genesisHash",
                    ]
                })))
            })
            .method_handler("chainSpec_v1_genesisHash", |_params| async {
                Ok::<_, subxt_rpcs::Error>(Json(serde_json::json!(
                    "0x0000000000000000000000000000000000000000000000000000000000000000"
                )))
            })
            .subscription_handler("chainHead_v1_follow", move |_params, _unsub| {
                let started = started.clone();
                let senders = senders.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    senders.lock().unwrap().push(tx);
                    Ok::<_, subxt_rpcs::Error>((rx, "sub-0"))
                }
            })
            .build();
        (mock, follow_started, follow_senders)
    }

    async fn wait_for_follow(follow_started: &AtomicUsize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while follow_started.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background driver should subscribe to chainHead_v1_follow");
    }

    async fn wait_for_alive_tasks(metrics: &tokio::runtime::RuntimeMetrics, target: usize) -> bool {
        tokio::time::timeout(Duration::from_secs(2), async {
            while metrics.num_alive_tasks() != target {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_client_stops_background_driver() {
        let metrics = tokio::runtime::Handle::current().metrics();
        let baseline = metrics.num_alive_tasks();
        let (mock, follow_started, follow_senders) = mock_rpc();
        let client =
            OnlineClient::<SubstrateConfig>::from_rpc_client(subxt_rpcs::RpcClient::new(mock))
                .await
                .unwrap();
        wait_for_follow(&follow_started).await;
        assert!(
            metrics.num_alive_tasks() > baseline,
            "driver task should be running"
        );

        drop(client);
        assert!(
            wait_for_alive_tasks(&metrics, baseline).await,
            "background driver task should stop after all clients are dropped"
        );
        assert!(
            follow_senders
                .lock()
                .unwrap()
                .iter()
                .all(|tx| tx.is_closed()),
            "follow subscription should be dropped with the driver"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cloned_client_keeps_background_driver_alive() {
        let metrics = tokio::runtime::Handle::current().metrics();
        let baseline = metrics.num_alive_tasks();
        let (mock, follow_started, follow_senders) = mock_rpc();
        let client =
            OnlineClient::<SubstrateConfig>::from_rpc_client(subxt_rpcs::RpcClient::new(mock))
                .await
                .unwrap();
        let clone = client.clone();
        wait_for_follow(&follow_started).await;

        drop(client);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            metrics.num_alive_tasks() > baseline,
            "driver task should stay alive while a client clone remains"
        );
        assert!(
            follow_senders
                .lock()
                .unwrap()
                .iter()
                .all(|tx| !tx.is_closed()),
            "follow subscription should stay open while a client clone remains"
        );

        drop(clone);
        assert!(
            wait_for_alive_tasks(&metrics, baseline).await,
            "background driver task should stop after the last client clone is dropped"
        );
        assert!(
            follow_senders
                .lock()
                .unwrap()
                .iter()
                .all(|tx| tx.is_closed()),
            "follow subscription should be dropped with the driver"
        );
    }
}
