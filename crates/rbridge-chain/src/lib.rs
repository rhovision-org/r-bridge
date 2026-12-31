//! The rholo node seam.
//!
//! Deploy encoding, secp256k1 signing, REV addresses, the node HTTP transport and
//! finality polling come from the pinned `rcash-chain` crate. This module adds only the
//! operations r-bridge needs, so the web app (wasm) and the CLI (native) share one path.

#![forbid(unsafe_code)]

pub use rcash_chain::error::ChainError;
pub use rcash_chain::node::{BlockInfo, DeployStatus, ExploreResponse, NodeClient};
pub use rcash_chain::poll::PollPolicy;
pub use rcash_chain::{
    eth_address_from_public_key, rev_address_from_eth_address, ChainIdentity, DeployDomain,
    DeployOptions, DiscoveryMode, GenesisHash, KeyPair, PoolOptions,
};

/// The 20-byte Ethereum address (lowercase hex, no `0x`) of a key. The same key addresses
/// both Ethereum and rholo; the vault and the rholo ledger use different representations.
pub fn eth_address(key: &KeyPair) -> Result<String, ChainError> {
    eth_address_from_public_key(key.public_bytes())
}

/// Sign a 32-byte digest in the 65-byte `r || s || v` form the EVM/TVM vault recovers.
/// This is the counterpart of [`KeyPair::sign_prehash`], which produces DER for rholo.
pub fn sign_eth_prehash(key: &KeyPair, digest: &[u8]) -> Result<[u8; 65], ChainError> {
    use k256::ecdsa::SigningKey;
    if digest.len() != 32 {
        return Err(ChainError::Crypto(format!(
            "prehash is {} bytes, expected 32",
            digest.len()
        )));
    }
    let signing = SigningKey::from_slice(key.secret_bytes())
        .map_err(|e| ChainError::Crypto(e.to_string()))?;
    let (signature, recovery) = signing.sign_prehash_recoverable(digest);
    let mut out = [0u8; 65];
    out[..64].copy_from_slice(&signature.to_bytes());
    out[64] = recovery.to_byte() + 27;
    Ok(out)
}

/// A connected rholo node. The inner client is the pinned r-cash implementation; this
/// wrapper exists so r-bridge's SDK and WASM facade do not depend on r-cash directly.
pub struct RholoNode {
    client: NodeClient,
    identity: Option<ChainIdentity>,
}

impl RholoNode {
    pub fn new(url: impl Into<String>) -> Result<Self, ChainError> {
        Ok(Self {
            client: NodeClient::new(url)?,
            identity: None,
        })
    }

    /// Open a write-capable client only with an independently reviewed chain identity.
    pub fn with_identity(
        url: impl Into<String>,
        network_id: &str,
        shard_id: &str,
        genesis_hex: &str,
    ) -> Result<Self, ChainError> {
        if network_id.trim().is_empty() {
            return Err(ChainError::SigningDomainUnconfigured {
                detail: "a reviewed network id is required".into(),
            });
        }
        let identity = ChainIdentity::new(
            Some(network_id.to_string()),
            shard_id,
            GenesisHash::parse_hex(genesis_hex)?,
        )?;
        let options = PoolOptions {
            discovery: DiscoveryMode::Disabled,
            shard_id: identity.shard_id.clone(),
            network_id: identity.network_id.clone(),
            ..Default::default()
        };
        Ok(Self {
            client: NodeClient::new_with_options(url, options)?,
            identity: Some(identity),
        })
    }

    fn identity(&self) -> Result<&ChainIdentity, ChainError> {
        self.identity
            .as_ref()
            .ok_or_else(|| ChainError::SigningDomainUnconfigured {
                detail: "a reviewed chain identity is required for writes".into(),
            })
    }

    pub fn client(&self) -> &NodeClient {
        &self.client
    }

    pub fn base_url(&self) -> &str {
        self.client.base_url()
    }

    pub async fn status(&self) -> Result<serde_json::Value, ChainError> {
        self.client.status().await
    }

    pub async fn latest_block_number(&self) -> Result<i64, ChainError> {
        self.client.latest_block_number().await
    }

    pub async fn is_finalized(&self, block_hash: &str) -> Result<bool, ChainError> {
        self.client.is_finalized(block_hash).await
    }

    /// Submit once to the exact endpoint whose network, shard and genesis were checked.
    pub async fn submit_checked(
        &self,
        key: &KeyPair,
        term: &str,
        phlo_limit: i64,
        phlo_price: i64,
    ) -> Result<String, ChainError> {
        let identity = self.identity()?;
        let plan = self
            .client
            .plan_write_checked(phlo_price, Some(identity))
            .await?;
        let data = DeployOptions::new(term)
            .phlo(phlo_limit, plan.phlo_price)
            .shard_id(identity.shard_id.clone())
            .valid_after_block_number(plan.anchor)
            .build()?;
        let signed = key.sign_deploy(
            data,
            &DeployDomain::Chain {
                genesis_hash: identity.genesis_hash,
            },
        )?;
        let body = serde_json::to_string(&signed.request_body())?;
        self.client.bind_write(&signed.deploy_id, &plan.base);
        self.client
            .deploy_body_on(&plan.base, &body, &signed.deploy_id, term.len())
            .await?;
        Ok(signed.deploy_id)
    }

    /// Return success only after the exact carrying block proves accepted, nonerrored
    /// inclusion, finality and the same chain identity.
    pub async fn deploy_status(
        &self,
        deploy_id: &str,
        policy: PollPolicy,
    ) -> Result<DeployStatus, ChainError> {
        let identity = self.identity()?;
        let status = self.client.deploy_status(deploy_id).await?;
        if status.is_success() {
            let inclusion = self
                .client
                .verify_inclusion(deploy_id, &status, Some(identity), policy)
                .await?;
            if inclusion.errored {
                return Err(ChainError::DeployFailed {
                    error: "the finalized carrying block marks this deploy as errored".into(),
                    block_hash: Some(inclusion.block_hash),
                });
            }
        }
        Ok(status)
    }

    pub async fn explore(&self, term: &str) -> Result<ExploreResponse, ChainError> {
        self.client.explore(term).await
    }

    pub async fn last_finalized_block(&self) -> Result<BlockInfo, ChainError> {
        self.client.last_finalized_block().await
    }
}

impl std::fmt::Debug for RholoNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RholoNode")
            .field("base_url", &self.client.base_url())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_can_be_constructed_without_network_access() {
        let node = RholoNode::new("http://127.0.0.1:40403").expect("node");
        assert_eq!(node.base_url(), "http://127.0.0.1:40403");
    }

    #[test]
    fn signing_a_prehash_produces_a_verifying_der_signature() {
        let key = KeyPair::from_secret_hex(
            "a68a6e6cca30f81bd24a719f3145d20e8424bd7b396309b0708a16c7d8000b76",
        )
        .expect("key");
        let digest = [7_u8; 32];
        let sig = key.sign_prehash(&digest).expect("sign");
        assert!(key.verify_prehash(&digest, &sig));
        assert_ne!(key.public_hex().len(), 0);
        assert!(key.rev_address().is_ok());
    }

    #[test]
    fn eth_signature_recovers_to_the_eth_address() {
        use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};

        let key = KeyPair::from_secret_hex(
            "a68a6e6cca30f81bd24a719f3145d20e8424bd7b396309b0708a16c7d8000b76",
        )
        .expect("key");
        let digest = [9_u8; 32];
        let sig = sign_eth_prehash(&key, &digest).expect("sign");
        assert!(sig[64] == 27 || sig[64] == 28);
        let signature = Signature::from_slice(&sig[..64]).expect("r||s");
        let recovery = RecoveryId::from_byte(sig[64] - 27).expect("recovery");
        let recovered =
            VerifyingKey::recover_from_prehash(&digest, &signature, recovery).expect("recover");
        let expected = eth_address(&key).expect("address");
        let actual = eth_address_from_public_key(recovered.to_sec1_point(false).as_bytes())
            .expect("address");
        assert_eq!(actual, expected);
    }

    use async_trait::async_trait;
    use rcash_chain::node::transport::{HttpRequest, HttpResponse, Transport};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Posts = Arc<Mutex<Vec<serde_json::Value>>>;

    struct Fixture {
        genesis: String,
        reject: bool,
        posts: Posts,
    }

    #[async_trait(?Send)]
    impl Transport for Fixture {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, ChainError> {
            let body = if request.url.ends_with("/api/v1/status") {
                serde_json::json!({
                    "address": "aa",
                    "networkId": "fixture",
                    "shardId": "/root",
                    "latestBlockNumber": 100,
                    "minPhloPrice": 1,
                    "proposer": true,
                    "acceptsDeploys": true
                })
            } else if request.url.ends_with("/api/v1/shards") {
                serde_json::json!({
                    "primaryShard": "/root",
                    "shardCount": 1,
                    "shards": [{
                        "shardId": "/root", "primary": true,
                        "genesisHash": self.genesis, "latestBlockNumber": 100
                    }]
                })
            } else if request.url.ends_with("/api/v1/deploy") {
                self.posts
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(request.body.as_deref().unwrap()).unwrap());
                return Ok(HttpResponse {
                    status: 200,
                    body: "Deployed".into(),
                    retry_after: None,
                });
            } else if request.url.contains("/deploy-status/") {
                serde_json::json!({
                    "ProcessedWithSuccess": {
                        "deployResult": [],
                        "block": {
                            "blockHash": "beef", "blockNumber": 1,
                            "shardId": "/root", "timestamp": 0
                        }
                    }
                })
            } else if request.url.contains("/api/v1/block/") {
                let posts = self.posts.lock().unwrap();
                let sig = posts[0]["signature"].as_str().unwrap();
                let rejected = if self.reject { vec![sig] } else { vec![] };
                serde_json::json!({
                    "blockInfo": {
                        "blockHash": "beef", "blockNumber": 1, "shardId": "/root",
                        "rejectedDeploys": rejected
                    },
                    "deploys": [{"sig": sig, "errored": false, "systemDeployError": ""}]
                })
            } else if request.url.contains("/api/is-finalized/") {
                serde_json::json!(true)
            } else {
                panic!("unexpected fixture request {}", request.url);
            };
            Ok(HttpResponse {
                status: 200,
                body: body.to_string(),
                retry_after: None,
            })
        }
    }

    fn fixture(genesis: &str, reject: bool) -> (RholoNode, Posts) {
        let posts = Arc::new(Mutex::new(Vec::new()));
        let identity = ChainIdentity::new(
            Some("fixture".into()),
            "/root",
            GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
        )
        .unwrap();
        let options = PoolOptions {
            discovery: DiscoveryMode::Disabled,
            shard_id: identity.shard_id.clone(),
            network_id: identity.network_id.clone(),
            ..Default::default()
        };
        let transport = Arc::new(Fixture {
            genesis: genesis.to_string(),
            reject,
            posts: posts.clone(),
        });
        let client = NodeClient::with_options("http://fixture:40403", transport, options).unwrap();
        (
            RholoNode {
                client,
                identity: Some(identity),
            },
            posts,
        )
    }

    fn fixture_key() -> KeyPair {
        KeyPair::from_secret_hex(&"01".repeat(32)).unwrap()
    }

    #[tokio::test]
    async fn absent_or_wrong_identity_never_submits() {
        let (mut node, posts) = fixture(&"cd".repeat(32), false);
        assert!(matches!(
            node.submit_checked(&fixture_key(), "Nil", 100_000, 1).await,
            Err(ChainError::GenesisMismatch { .. })
        ));
        node.identity = None;
        assert!(matches!(
            node.submit_checked(&fixture_key(), "Nil", 100_000, 1).await,
            Err(ChainError::SigningDomainUnconfigured { .. })
        ));
        assert!(posts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn checked_submission_signs_d1_and_success_requires_carrying_block() {
        for reject in [false, true] {
            let (node, posts) = fixture(&"ab".repeat(32), reject);
            let key = fixture_key();
            let id = node.submit_checked(&key, "Nil", 100_000, 1).await.unwrap();
            {
                let posts = posts.lock().unwrap();
                assert_eq!(posts.len(), 1);
                let data: rcash_chain::DeployData =
                    serde_json::from_value(posts[0]["data"].clone()).unwrap();
                let expected = key
                    .sign_deploy(
                        data.clone(),
                        &DeployDomain::Chain {
                            genesis_hash: GenesisHash::parse_hex(&"ab".repeat(32)).unwrap(),
                        },
                    )
                    .unwrap();
                let legacy = key.sign_deploy_legacy(data).unwrap();
                assert_eq!(id, expected.deploy_id);
                assert_ne!(id, legacy.deploy_id);
            }
            let policy = PollPolicy::new(Duration::from_millis(1), Duration::from_millis(50));
            let result = node.deploy_status(&id, policy).await;
            if reject {
                assert!(matches!(result, Err(ChainError::MergeRejected { .. })));
            } else {
                assert!(result.unwrap().is_success());
            }
        }
    }
}
