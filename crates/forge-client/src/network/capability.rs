//! D 档 T18：client 侧 capability 租约（13-03 §14）。
//!
//! `CapabilityLease` 持有一个短期 capability token（`fgc1.<payload>.<sig>`）+ 它的过期时间。
//! `ensure_fresh` 在新 operation 前检查「现在 + margin < expiresAt」，快到期就刷新一次——
//! 用 `refresh_lock`（async Mutex）做 singleflight：并发多个 operation 同时发现快到期时，
//! 只有第一个真正发起 refresh，其余拿到锁后 double-check 发现已经刷新过了、直接返回。

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 一个短期 capability 租约：token + 过期时间（wall-clock 毫秒）。`refresh` 产出的是一对
/// (新 token, 新 expiresAt)。
pub struct CapabilityLease {
    token: RwLock<String>,
    expires_at_ms: AtomicU64,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl CapabilityLease {
    pub fn new(token: String, expires_at_ms: u64) -> Self {
        Self {
            token: RwLock::new(token),
            expires_at_ms: AtomicU64::new(expires_at_ms),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 当前 token 的拷贝（capability 是离线可验证的，调用方拿去拼 SessionOpen）。
    pub fn token(&self) -> String {
        self.token.read().expect("capability token 锁中毒").clone()
    }

    pub fn expires_at_ms(&self) -> u64 {
        self.expires_at_ms.load(Ordering::SeqCst)
    }

    /// 若「现在 + margin」已不早于过期时间，则刷新一次（singleflight）。`refresh` 只在需要时
    /// 被 poll；返回的 (token, expiresAt) 写回租约。
    pub async fn ensure_fresh(
        &self,
        margin_ms: u64,
        refresh: impl Future<Output = Result<(String, u64)>>,
    ) -> Result<()> {
        if self.is_fresh(margin_ms) {
            return Ok(());
        }
        // singleflight：只让一个刷新真正跑，其余在锁上等；拿到锁后 double-check（可能已刷新）。
        let _guard = self.refresh_lock.lock().await;
        if self.is_fresh(margin_ms) {
            return Ok(());
        }
        let (token, expires_at_ms) = refresh.await?;
        *self.token.write().expect("capability token 锁中毒") = token;
        self.expires_at_ms.store(expires_at_ms, Ordering::SeqCst);
        Ok(())
    }

    fn is_fresh(&self, margin_ms: u64) -> bool {
        now_millis() + margin_ms < self.expires_at_ms.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;

    #[test]
    fn fresh_lease_does_not_refresh() {
        let lease = CapabilityLease::new("tok1".into(), now_millis() + 60_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let fut = async move {
            calls2.fetch_add(1, AtomicOrdering::SeqCst);
            Ok::<_, anyhow::Error>(("tok2".to_string(), 0))
        };
        // 用 tokio runtime 跑 ensure_fresh。
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(lease.ensure_fresh(10_000, fut)).unwrap();
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 0, "还新鲜就不该刷新");
    }

    #[tokio::test]
    async fn expired_lease_refreshes_and_writes_back() {
        let lease = CapabilityLease::new("tok1".into(), 0); // 已过期
        lease.ensure_fresh(10_000, async { Ok::<_, anyhow::Error>(("tok2".to_string(), now_millis() + 60_000)) }).await.unwrap();
        assert_eq!(lease.token(), "tok2");
        assert!(lease.expires_at_ms() > now_millis());
    }

    #[tokio::test]
    async fn concurrent_ensure_fresh_refreshes_only_once() {
        let lease = Arc::new(CapabilityLease::new("tok1".into(), 0));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let lease = lease.clone();
            let calls = calls.clone();
            handles.push(tokio::spawn(async move {
                lease.ensure_fresh(10_000, async {
                    calls.fetch_add(1, AtomicOrdering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    Ok::<_, anyhow::Error>(("tok2".to_string(), now_millis() + 60_000))
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        // 反证：singleflight 失效（去掉 refresh_lock 或锁内不 double-check）时这里会是 8。
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1, "并发 ensure_fresh 只该刷新一次");
    }
}
