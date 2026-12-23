use super::{
    AppConfig, ControlSettings, CredentialsStore, ProviderConfig, RoleRoute, RoleRoutes,
    SecretSource, reference,
};
use crate::models::{ModelError, Routes, RoutingConfig};

pub fn normalize_v03(config: &RoutingConfig) -> Result<AppConfig, ModelError> {
    let routes = &config.routing;
    let app = AppConfig {
        providers: config
            .profiles
            .iter()
            .map(|(name, p)| {
                (
                    name.clone(),
                    ProviderConfig {
                        kind: p.adapter.clone(),
                        cache: p.cache.clone(),
                        endpoint: p.endpoint.clone(),
                        model: p.model.clone(),
                        api_key_env: p.api_key_env.clone(),
                        thinking: p.thinking,
                        supports_store_false: p.supports_store_false,
                        tools: p.tools,
                        strict_confirmed_playback: p.strict_confirmed_playback,
                        lifecycle: p.lifecycle,
                        reasoning_effort: p.reasoning_effort.clone(),
                        timeout_secs: p.timeout_secs,
                        vision_max_edge: p.vision_max_edge,
                        ..Default::default()
                    },
                )
            })
            .collect(),
        routing: RoleRoutes {
            speech: routes.speech.as_str().into(),
            brain: routes.brain.as_str().into(),
            motor: routes.motor.as_str().into(),
            verify: routes.verify.as_str().into(),
            ..Default::default()
        },
        control: ControlSettings {
            verify_roi: config.verify_roi,
            ..Default::default()
        },
        ..Default::default()
    };
    app.validate()?;
    Ok(app)
}

/// v0.3 accepts only references to process variables or entries in its default
/// env file. Custom-store values stay in AppConfig::resolve_role's result.
pub fn to_routing_config(
    app: &AppConfig,
    store: Option<&dyn CredentialsStore>,
) -> Result<RoutingConfig, ModelError> {
    app.validate()?;
    for (role, route) in app.routing.iter() {
        let Some(provider) = app.providers.get(route.provider()) else {
            continue;
        };
        let options = match (
            !provider.http_headers.is_empty(),
            provider.transcription_language.is_some(),
        ) {
            (false, false) => continue,
            (true, false) => "http_headers",
            (false, true) => "transcription_language",
            (true, true) => "http_headers and transcription_language",
        };
        if app.active_provider(role, route)?.is_some() {
            return Err(ModelError::Config(format!(
                "The {role} provider requires v1 routing for {options}"
            )));
        }
    }
    let mut profiles = app
        .providers
        .iter()
        .map(|(name, p)| (name.clone(), p.profile()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut project = |role: &str, route: &RoleRoute| -> Result<String, ModelError> {
        let name = route.provider();
        let Some(provider) = app.active_provider(role, route)? else {
            return Ok(name.into());
        };
        let mut profile = provider.profile();
        // v0.3 retains implicit defaults. Qwen's regional origin cannot be
        // reconstructed from ProfileConfig after workspace and region are gone.
        if profile.adapter != "qwen-omni-realtime" {
            profile.endpoint.clone_from(&app.providers[name].endpoint);
        }
        if let Some(store) = store {
            let (_, source) = store.resolve(&provider)?;
            if source == SecretSource::CredentialsFile
                && let Some(key) = &provider.credential_name
            {
                reference(key, true)?;
                profile.api_key_env = Some(key.clone());
            }
        } else if profile.api_key_env.is_none()
            && let Some(key) = &provider.credential_name
        {
            reference(key, true)?;
            profile.api_key_env = Some(key.clone());
        }
        let mut separate = matches!(route, RoleRoute::WithModel { .. });
        if profile.adapter == "openai-compat" && matches!(role, "verify" | "motor" | "speech") {
            profile.api_key_env = profile.credential_env().map(str::to_owned);
            profile.endpoint = provider.endpoint;
            profile.adapter = match role {
                "verify" => "cloud-verify",
                "motor" => "openai-grounding",
                _ => "openai-transcribe",
            }
            .into();
            separate = true;
        }
        let mut key = name.to_owned();
        if separate {
            key = format!("{name}.{role}");
            while profiles.contains_key(&key) {
                key.push('_');
            }
        }
        profiles.insert(key.clone(), profile);
        Ok(key)
    };
    let r = &app.routing;
    let routing = Routes {
        speech: project("speech", &r.speech)?,
        brain: project("brain", &r.brain)?,
        motor: project("motor", &r.motor)?,
        verify: project("verify", &r.verify)?,
    };
    Ok(RoutingConfig {
        routing,
        profiles,
        verify_roi: app.control.verify_roi,
    })
}
