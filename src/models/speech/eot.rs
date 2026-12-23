//! One advisory prediction per pause. Failures leave the silence gate unchanged.
use std::{sync::Arc, time::Duration};

use super::{Ctx, Input, ModelError, Output, POLICY, Pcm, Speech, SpeechEvent};
use crate::{
    config::SpeechEotConfig,
    models::{
        brain::transport::{Transport, parse_endpoint},
        wire::turn,
    },
};

#[derive(Clone)]
pub(super) struct Sidecar {
    http: Transport,
    loopback: bool,
    timeout: Duration,
    threshold: f32,
}

impl Sidecar {
    pub(super) async fn complete(&self, previous: &[i16], current: &[i16]) -> bool {
        let audio = turn::payload(previous, current);
        match tokio::time::timeout(self.timeout, turn::probability(&self.http, audio)).await {
            Ok(Some(p)) => p >= self.threshold,
            _ => true,
        }
    }
}

struct WithEot {
    speech: Arc<dyn Speech>,
    sidecar: Sidecar,
}

impl Speech for WithEot {
    fn voice_gate_hint(&self, hint: super::VoiceGateHint) -> bool {
        self.speech.voice_gate_hint(hint)
    }

    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let _ = POLICY.try_with(|slot| {
            if let Some(policy) = slot.borrow_mut().as_mut()
                && (!policy.local_only || self.sidecar.loopback)
            {
                policy.eot = Some(self.sidecar.clone());
            }
        });
        self.speech.open(ctx, pcm)
    }
}

/// Attach the optional control setting at binding time. Only a controlled
/// HTTP transcriber consumes it, never a file upload or a duplex session.
pub fn with_eot(
    speech: Arc<dyn Speech>,
    config: Option<&SpeechEotConfig>,
) -> Result<Arc<dyn Speech>, ModelError> {
    let Some(config) = config.filter(|c| c.enabled) else {
        return Ok(speech);
    };
    let endpoint = config
        .endpoint
        .as_deref()
        .ok_or_else(|| ModelError::Config("Speech EOT requires an endpoint".into()))?;
    let url = parse_endpoint(endpoint)?;
    let threshold = config.threshold.unwrap_or(0.5);
    if !matches!(url.scheme(), "http" | "https")
        || !(0.0..=1.0).contains(&threshold)
        || config.timeout_ms == Some(0)
    {
        return Err(ModelError::Config("Invalid speech EOT settings".into()));
    }
    let sidecar = Sidecar {
        http: Transport::new(endpoint, None, "authorization")?,
        loopback: super::loopback(&url),
        timeout: Duration::from_millis(config.timeout_ms.unwrap_or(200)),
        threshold,
    };
    Ok(Arc::new(WithEot { speech, sidecar }))
}
