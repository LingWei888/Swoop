//! High-availability multi-provider failover router with per-provider circuit breaking.

use crate::{ModelProfile, OperatorModel, PlanRequest, PlanResponse};
use anyhow::{Result, bail};
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Health state of a single provider slot in [`FailoverOperatorModel`].
#[derive(Debug, Clone)]
pub struct ProviderHealth {
    pub name: String,
    pub model_id: String,
    pub consecutive_failures: u32,
    pub circuit_open: bool,
}

struct Slot {
    model: Arc<dyn OperatorModel>,
    consecutive_failures: u32,
    open_until: Option<Instant>,
}

/// Wraps an ordered list of [`OperatorModel`] backends and automatically fails over to the next
/// healthy provider whenever a provider errors or hits its circuit breaker threshold.
pub struct FailoverOperatorModel {
    slots: Mutex<Vec<Slot>>,
    primary_profile: ModelProfile,
    failure_threshold: u32,
    cooldown: Duration,
}

impl FailoverOperatorModel {
    /// Construct a failover chain from one or more providers (in priority order).
    pub fn new(models: Vec<Arc<dyn OperatorModel>>) -> Result<Self> {
        let Some(first) = models.first() else {
            bail!("FailoverOperatorModel requires at least one provider");
        };
        let primary_profile = first.profile().clone();
        let slots = models
            .into_iter()
            .map(|model| Slot {
                model,
                consecutive_failures: 0,
                open_until: None,
            })
            .collect();
        Ok(Self {
            slots: Mutex::new(slots),
            primary_profile,
            failure_threshold: 2,
            cooldown: Duration::from_secs(60),
        })
    }

    pub fn with_circuit_breaker(mut self, failure_threshold: u32, cooldown: Duration) -> Self {
        self.failure_threshold = failure_threshold.max(1);
        self.cooldown = cooldown;
        self
    }

    /// Snapshot current health and circuit-breaker state for diagnostics / Control Center.
    pub fn health_snapshot(&self) -> Vec<ProviderHealth> {
        let now = Instant::now();
        let Ok(guard) = self.slots.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|s| ProviderHealth {
                name: s.model.profile().name.clone(),
                model_id: s.model.profile().model_id.clone(),
                consecutive_failures: s.consecutive_failures,
                circuit_open: s.open_until.is_some_and(|until| until > now),
            })
            .collect()
    }
}

#[async_trait]
impl OperatorModel for FailoverOperatorModel {
    fn profile(&self) -> &ModelProfile {
        &self.primary_profile
    }

    async fn plan(&self, request: &PlanRequest) -> Result<PlanResponse> {
        // Select candidate indices whose circuit breaker is closed (or cooldown elapsed).
        let candidates: Vec<(usize, Arc<dyn OperatorModel>)> = {
            let now = Instant::now();
            let guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("failover mutex poisoned"))?;
            let healthy: Vec<_> = guard
                .iter()
                .enumerate()
                .filter(|(_, s)| s.open_until.is_none_or(|until| now >= until))
                .map(|(i, s)| (i, s.model.clone()))
                .collect();
            if healthy.is_empty() {
                // If all circuits are open, still probe the entire chain as a last resort.
                guard
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (i, s.model.clone()))
                    .collect()
            } else {
                healthy
            }
        };

        let mut errors = Vec::new();
        for (idx, model) in candidates {
            match model.plan(request).await {
                Ok(resp) => {
                    if let Ok(mut guard) = self.slots.lock()
                        && let Some(slot) = guard.get_mut(idx)
                    {
                        if slot.consecutive_failures > 0 {
                            info!(provider = %model.profile().name, "provider recovered");
                        }
                        slot.consecutive_failures = 0;
                        slot.open_until = None;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    let pname = model.profile().name.clone();
                    warn!(provider = %pname, error = %err, "operator model failed; trying failover");
                    errors.push(format!("{pname}: {err}"));
                    if let Ok(mut guard) = self.slots.lock()
                        && let Some(slot) = guard.get_mut(idx)
                    {
                        slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
                        if slot.consecutive_failures >= self.failure_threshold {
                            slot.open_until = Some(Instant::now() + self.cooldown);
                        }
                    }
                }
            }
        }

        bail!(
            "all operator providers failed:\n  - {}",
            errors.join("\n  - ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockOperatorModel, ProviderKind, SpeedTier};
    use swoop_vision::{DisplayInfo, FrameFormat, ScreenFrame, ScreenRect};

    struct FailingModel {
        profile: ModelProfile,
    }

    #[async_trait]
    impl OperatorModel for FailingModel {
        fn profile(&self) -> &ModelProfile {
            &self.profile
        }
        async fn plan(&self, _request: &PlanRequest) -> Result<PlanResponse> {
            bail!("upstream 429 rate limited")
        }
    }

    #[tokio::test]
    async fn failover_router_switches_to_healthy_backup_and_opens_circuit() {
        let primary = Arc::new(FailingModel {
            profile: ModelProfile {
                name: "primary-down".into(),
                provider: ProviderKind::OpenAi,
                base_url: "http://down".into(),
                model_id: "gpt-4.1".into(),
                tier: SpeedTier::Fast,
            },
        });
        let backup = Arc::new(MockOperatorModel::default());
        let router = FailoverOperatorModel::new(vec![primary, backup])
            .unwrap()
            .with_circuit_breaker(1, Duration::from_secs(60));

        let req = PlanRequest {
            instruction: "Open calculator".into(),
            step_index: 0,
            frame: ScreenFrame {
                display: DisplayInfo {
                    id: "m".into(),
                    name: "M".into(),
                    bounds: ScreenRect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 100,
                    },
                    scale_factor: 1.0,
                    is_primary: true,
                },
                width: 100,
                height: 100,
                bytes: Vec::new(),
                format: FrameFormat::Jpeg,
            },
            foreground_process: None,
            foreground_title: None,
            foreground_elevated: false,
            is_admin: false,
            high_res: false,
            history: Vec::new(),
        };

        let resp = router.plan(&req).await.unwrap();
        assert!(!resp.actions.is_empty());

        let health = router.health_snapshot();
        assert_eq!(health.len(), 2);
        assert!(health[0].circuit_open);
        assert!(!health[1].circuit_open);
    }
}
