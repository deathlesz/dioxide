//! Route-indexed clients and merged model discovery.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dx_chatgpt::ChatGptClient;
use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, Provider, ProviderRequest, ProviderStream};
use dx_http::ProxyPolicy;
use dx_litellm::{KeyInfo, LiteLlmClient};
use dx_opencode::OpenCodeGoClient;
use dx_openrouter::OpenRouterClient;

/// The provider id OpenRouter models are tagged with.
pub const OPENROUTER: &str = dx_core::route::OPENROUTER;
/// The provider id OpenCode Go models are tagged with.
pub const OPENCODE_GO: &str = dx_core::route::OPENCODE_GO;
/// The provider id LiteLLM models are tagged with.
pub const LITELLM: &str = dx_core::route::LITELLM;

/// OpenRouter's fixed production endpoint. `dx-openrouter` owns the value; the
/// constant is repeated here because that crate keeps its `DEFAULT_BASE_URL`
/// internal.
const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Which client a request is sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    OpenRouter,
    OpencodeGo,
    ChatGpt,
    Litellm,
}

impl Route {
    pub const ALL: [Self; 4] = [
        Self::OpenRouter,
        Self::OpencodeGo,
        Self::ChatGpt,
        Self::Litellm,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::OpenRouter => OPENROUTER,
            Self::OpencodeGo => OPENCODE_GO,
            Self::ChatGpt => dx_core::route::CHATGPT,
            Self::Litellm => LITELLM,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|route| route.id() == id)
    }

    /// Whether the route authenticates with an API key `auth.json` can store.
    ///
    /// The ChatGPT subscription signs in and keeps a grant instead, so it is
    /// never the target of a stored key.
    pub fn stores_api_key(self) -> bool {
        self != Self::ChatGpt
    }

    /// The user-facing provider name, as the picker and login prompt show it.
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter",
            Self::OpencodeGo => "OpenCode Go",
            Self::ChatGpt => "ChatGPT",
            Self::Litellm => "LiteLLM",
        }
    }

    /// The concise, actionable message for a selected route with no credential.
    pub fn missing_credentials_message(self) -> &'static str {
        match self {
            Self::OpenRouter => {
                "OpenRouter credentials are missing. Run dx login openrouter or set OPENROUTER_API_KEY."
            }
            Self::OpencodeGo => {
                "OpenCode Go credentials are missing. Run dx login opencode-go or set OPENCODE_GO_API_KEY."
            }
            Self::Litellm => {
                "LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY."
            }
            Self::ChatGpt => "ChatGPT credentials are missing. Run dx login chatgpt.",
        }
    }
}

/// The merged catalog: every discovered model, plus one warning per
/// provider whose catalog could not be loaded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    pub models: Vec<ModelInfo>,
    pub warnings: Vec<String>,
}

/// One route's installed client entry: provider handle plus any usage client.
type InstalledRoute = (
    Option<Arc<dyn Provider>>,
    Option<Arc<OpenCodeGoClient>>,
    Option<Arc<LiteLlmClient>>,
);

/// A built LiteLLM client entry: the provider handle with its cache scope
/// plus the usage client, ready to install together.
type LiteLlmClientEntry = (
    Option<(Arc<dyn Provider>, Option<PathBuf>)>,
    Option<Arc<LiteLlmClient>>,
);

/// What one limits read for a route produced.
pub(crate) enum RouteLimits {
    /// The provider returned its current usage windows.
    Available(dx_opencode::UsageLimits),
    Litellm(KeyInfo),
    /// The route has no documented read-only subscription quota source.
    Unavailable(&'static str),
    /// The route supports limits, but no credential is active.
    NotConnected,
    /// The provider request failed without carrying a response body.
    Failed(ProviderError),
}

/// Why OpenRouter is not queried for subscription limits.
const OPENROUTER_LIMITS_UNAVAILABLE: &str =
    "OpenRouter is not a subscription route; subscription limits are not queried";

/// Why ChatGPT has no provider limits read.
const CHATGPT_LIMITS_UNAVAILABLE: &str = "ChatGPT provider usage is not available";

struct Clients {
    entries: BTreeMap<Route, Arc<dyn Provider>>,
    scopes: BTreeMap<Route, PathBuf>,
    generation: u64,
    go_usage: Option<Arc<OpenCodeGoClient>>,
    litellm_usage: Option<Arc<LiteLlmClient>>,
    /// The canonical LiteLLM endpoint installed with the current client. It
    /// lives beside the entries so the URL and its client can never disagree.
    litellm_base_url: String,
}

impl Default for Clients {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            scopes: BTreeMap::new(),
            generation: 0,
            go_usage: None,
            litellm_usage: None,
            litellm_base_url: dx_litellm::DEFAULT_BASE_URL.to_owned(),
        }
    }
}

pub struct RoutingProvider {
    clients: Arc<Mutex<Clients>>,
    publication: Arc<Mutex<()>>,
    cache_root: Option<PathBuf>,
    opencode_base_url: String,
    proxy: ProxyPolicy,
}

impl std::fmt::Debug for RoutingProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingProvider").finish_non_exhaustive()
    }
}

impl RoutingProvider {
    pub fn new(settings: &crate::config::Settings) -> Result<Self, ProviderError> {
        let routing = Self {
            clients: Arc::new(Mutex::new(Clients {
                litellm_base_url: settings.litellm_base_url.clone(),
                ..Clients::default()
            })),
            publication: Arc::default(),
            cache_root: settings.catalog_cache_root.clone(),
            opencode_base_url: crate::config::DEFAULT_OPENCODE_GO_BASE_URL.to_owned(),
            proxy: settings.proxy.clone(),
        };
        for (route, key) in [
            (Route::OpenRouter, settings.openrouter_api_key.as_ref()),
            (Route::OpencodeGo, settings.opencode_go_api_key.as_ref()),
            (Route::Litellm, settings.litellm_api_key.as_ref()),
        ] {
            let key = key.map(dx_core::Secret::expose);
            routing.set_credential(route, key)?;
        }

        if let Some(path) = &settings.chatgpt_auth_path {
            routing.set_chatgpt(path, true)?;
        }
        Ok(routing)
    }

    /// Replace the LiteLLM endpoint in use and reinstall its client.
    ///
    /// Called after a login or logout changes the saved gateway URL. The new
    /// client and cache scope are built and validated before anything is
    /// installed; the endpoint, client, and usage client are then swapped
    /// together under the publication lock, so a rejected URL or client
    /// leaves the previous endpoint and client in force.
    pub(crate) fn set_litellm_endpoint(
        &self,
        base_url: String,
        key: Option<&str>,
    ) -> Result<(), ProviderError> {
        let url = dx_litellm::url::LiteLlmUrl::parse(&base_url)
            .map_err(|error| ProviderError::Other(error.to_string()))?;
        let canonical = url.canonical();
        let (entry, litellm_usage) = self.litellm_entry(key, &canonical, &url)?;

        let _publication = self
            .publication
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        clients.generation += 1;
        clients.litellm_base_url = canonical;
        clients.scopes.remove(&Route::Litellm);
        if let Some((client, scope)) = entry {
            clients.entries.insert(Route::Litellm, client);
            clients
                .scopes
                .extend(scope.map(|path| (Route::Litellm, path)));
        } else {
            clients.entries.remove(&Route::Litellm);
        }
        clients.litellm_usage = litellm_usage;

        Ok(())
    }

    /// Build the LiteLLM client, cache scope, and usage client for one
    /// endpoint before any of them replaces live state.
    fn litellm_entry(
        &self,
        key: Option<&str>,
        canonical: &str,
        url: &dx_litellm::url::LiteLlmUrl,
    ) -> Result<LiteLlmClientEntry, ProviderError> {
        let scope = crate::catalog_cache::scope(
            self.cache_root.as_deref(),
            Route::Litellm,
            &url.model_group_info(),
            "",
        );
        let Some(key) = key.filter(|key| !key.trim().is_empty()) else {
            return Ok((None, None));
        };
        let client = Arc::new(LiteLlmClient::with_base_url_and_proxy(
            canonical,
            key,
            &self.proxy,
        )?);
        let provider: Arc<dyn Provider> = client.clone();

        Ok((Some((provider, scope)), Some(client)))
    }

    pub fn litellm_base_url(&self) -> String {
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .litellm_base_url
            .clone()
    }

    pub(crate) fn set_chatgpt(
        &self,
        path: &std::path::Path,
        connected: bool,
    ) -> Result<(), ProviderError> {
        let entry = if connected {
            let revision = crate::auth::read_chatgpt(path)
                .ok()
                .flatten()
                .and_then(|registration| registration.grant)
                .filter(|grant| grant.tokens.is_some())
                .map(|grant| grant.revision)
                .ok_or_else(subscription_unavailable)?;
            let scope = crate::catalog_cache::scope(
                self.cache_root.as_deref(),
                Route::ChatGpt,
                dx_chatgpt::CATALOG_ENDPOINT,
                &revision,
            );
            let source = ChatGptSource {
                path: path.to_owned(),
                revision,
                proxy: self.proxy.clone(),
            };
            let client = Arc::new(ChatGptClient::new_with_proxy(
                Arc::new(source),
                &self.proxy,
            )?);
            let provider: Arc<dyn Provider> = client;
            Some((provider, scope))
        } else {
            None
        };
        self.replace_entry(Route::ChatGpt, entry, None, None);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn from_clients(
        openrouter: Option<Arc<dyn Provider>>,
        opencode: Option<Arc<dyn Provider>>,
    ) -> Self {
        Self {
            clients: Arc::new(Mutex::new(Clients {
                entries: [
                    (Route::OpenRouter, openrouter),
                    (Route::OpencodeGo, opencode),
                ]
                .into_iter()
                .filter_map(|(route, client)| client.map(|client| (route, client)))
                .collect(),
                ..Clients::default()
            })),
            publication: Arc::default(),
            cache_root: None,
            opencode_base_url: dx_opencode::DEFAULT_BASE_URL.to_owned(),
            proxy: ProxyPolicy::default(),
        }
    }

    /// A routing provider whose OpenCode Go client points at a loopback server.
    #[cfg(test)]
    pub(crate) fn for_loopback_opencode_go(base_url: String, key: &str) -> Self {
        let mut routing = Self::from_clients(None, None);
        routing.opencode_base_url = base_url;
        routing.proxy = ProxyPolicy::default();
        routing
            .set_credential(Route::OpencodeGo, Some(key))
            .expect("loopback OpenCode Go client");
        routing
    }

    pub fn has_credentials(&self) -> bool {
        !self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .is_empty()
    }

    pub fn provider_authenticated(&self, route: Route) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .contains_key(&route)
    }

    pub(crate) fn set_credential(
        &self,
        route: Route,
        key: Option<&str>,
    ) -> Result<(), ProviderError> {
        if route == Route::Litellm {
            return self.set_litellm_endpoint(self.litellm_base_url(), key);
        }
        let (client, go_usage, litellm_usage): InstalledRoute =
            match key.filter(|key| !key.trim().is_empty()) {
                Some(key) => match route {
                    Route::OpenRouter => (
                        Some(Arc::new(OpenRouterClient::with_base_url_and_proxy(
                            OPENROUTER_BASE_URL,
                            key,
                            &self.proxy,
                        )?)),
                        None,
                        None,
                    ),
                    Route::OpencodeGo => {
                        let client = Arc::new(OpenCodeGoClient::with_base_url_and_proxy(
                            &self.opencode_base_url,
                            key,
                            &self.proxy,
                        )?);
                        let provider: Arc<dyn Provider> = client.clone();
                        (Some(provider), Some(client), None)
                    }
                    Route::Litellm | Route::ChatGpt => return Err(subscription_unavailable()),
                },
                None => (None, None, None),
            };
        // The cache is keyed by route and endpoint only: a credential never
        // reaches a snapshot path or payload.
        let endpoint = match route {
            Route::OpenRouter => format!("{OPENROUTER_BASE_URL}/models"),
            Route::OpencodeGo => format!("{}/v1/models", self.opencode_base_url),
            Route::Litellm | Route::ChatGpt => return Err(subscription_unavailable()),
        };
        let scope = crate::catalog_cache::scope(self.cache_root.as_deref(), route, &endpoint, "");
        self.replace_entry(
            route,
            client.map(|client| (client, scope)),
            go_usage,
            litellm_usage,
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn replace(
        &self,
        route: Route,
        entry: Option<(Arc<dyn Provider>, Option<PathBuf>)>,
    ) {
        self.replace_entry(route, entry, None, None);
    }

    fn replace_entry(
        &self,
        route: Route,
        entry: Option<(Arc<dyn Provider>, Option<PathBuf>)>,
        go_usage: Option<Arc<OpenCodeGoClient>>,
        litellm_usage: Option<Arc<LiteLlmClient>>,
    ) {
        let _publication = self.publication.lock().unwrap_or_else(|p| p.into_inner());
        let mut clients = self.clients.lock().unwrap_or_else(|p| p.into_inner());
        clients.generation += 1;
        clients.scopes.remove(&route);
        if let Some((client, scope)) = entry {
            clients.entries.insert(route, client);
            clients.scopes.extend(scope.map(|path| (route, path)));
        } else {
            clients.entries.remove(&route);
        }
        match route {
            Route::OpencodeGo => clients.go_usage = go_usage,
            Route::Litellm => clients.litellm_usage = litellm_usage,
            Route::OpenRouter | Route::ChatGpt => {}
        }
    }

    /// Read the selected route's current subscription limits.
    ///
    /// Only read quotas for a connected subscription with suitable authorization.
    pub(crate) async fn usage_limits(&self, route: Route) -> RouteLimits {
        match route {
            Route::OpenRouter => RouteLimits::Unavailable(OPENROUTER_LIMITS_UNAVAILABLE),
            // ChatGPT has no provider limits read: the retired backend meter
            // required a separate credential that dx no longer supports.
            Route::ChatGpt => RouteLimits::Unavailable(CHATGPT_LIMITS_UNAVAILABLE),
            Route::OpencodeGo => {
                let client = self
                    .clients
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .go_usage
                    .clone();
                let Some(client) = client else {
                    return RouteLimits::NotConnected;
                };
                match client.usage_limits().await {
                    Ok(limits) => RouteLimits::Available(limits),
                    Err(error) => RouteLimits::Failed(error),
                }
            }
            Route::Litellm => {
                let client = self
                    .clients
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .litellm_usage
                    .clone();
                let Some(client) = client else {
                    return RouteLimits::NotConnected;
                };
                match client.key_info().await {
                    Ok(info) => RouteLimits::Litellm(info),
                    Err(error) => RouteLimits::Failed(error),
                }
            }
        }
    }

    pub async fn cached_catalog(&self) -> Catalog {
        let scopes = self
            .clients
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .scopes
            .clone();
        tokio::task::spawn_blocking(move || {
            let models = scopes
                .into_iter()
                .filter_map(|(route, path)| crate::catalog_cache::load(&path, route))
                .flatten()
                .collect();
            Catalog {
                models,
                warnings: Vec::new(),
            }
        })
        .await
        .unwrap_or_default()
    }

    /// Metadata for one exact model on one route, when that route's adapter
    /// can read it.
    ///
    /// The answer carries the route's tag and never falls back to another
    /// route's catalog, so a pin can only ever adopt metadata from the provider
    /// it names. A blank key means no client for that route, which reports
    /// nothing rather than guessing.
    pub(crate) async fn model_info(
        &self,
        route: Route,
        model: &str,
    ) -> Result<Option<ModelInfo>, ProviderError> {
        let provider = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .get(&route)
            .cloned();
        let Some(provider) = provider else {
            return Ok(None);
        };

        let mut info = provider.model_info(model).await?;

        if let Some(info) = info.as_mut() {
            info.id = model.to_owned();
            info.provider = Some(route.id().to_owned());
        }

        Ok(info)
    }

    #[cfg(test)]
    pub(crate) async fn catalog(&self, timeout: Duration) -> Catalog {
        self.refresh(Catalog::default(), tokio::time::Instant::now() + timeout)
            .await
    }

    pub fn refresh(
        &self,
        cached: Catalog,
        deadline: tokio::time::Instant,
    ) -> impl std::future::Future<Output = Catalog> + use<> {
        let (clients, scopes, generation) = {
            let state = self.clients.lock().unwrap_or_else(|p| p.into_inner());
            (
                state.entries.clone(),
                state.scopes.clone(),
                state.generation,
            )
        };
        let state = Arc::clone(&self.clients);
        let publication = Arc::clone(&self.publication);

        async move {
            let found = futures_util::future::join_all(Route::ALL.into_iter().map(|route| {
                let client = clients.get(&route).cloned();
                let scope = scopes.get(&route).cloned();
                let state = Arc::clone(&state);
                let publication = Arc::clone(&publication);

                async move {
                    let started = std::time::Instant::now();
                    let result = fetch(client, deadline, route.id()).await;
                    if let Some(catalog) = &result {
                        tracing::debug!(
                            route = route.id(),
                            elapsed_ms = started.elapsed().as_millis(),
                            success = catalog.is_ok(),
                            "catalog discovery finished"
                        );
                    }

                    let result = match (result, scope) {
                        (Some(Ok(models)), Some(path)) => tokio::task::spawn_blocking(move || {
                            // Serialize publication with credential changes, but
                            // never hold the inference client lock during I/O.
                            let _publication =
                                publication.lock().unwrap_or_else(|p| p.into_inner());
                            if state.lock().unwrap_or_else(|p| p.into_inner()).generation
                                != generation
                            {
                                return None;
                            }

                            let _ = crate::catalog_cache::publish(&path, &models);
                            Some(Ok(models))
                        })
                        .await
                        .unwrap_or_default(),
                        (result, _) => result,
                    };
                    (route, result)
                }
            }))
            .await;
            if state.lock().unwrap_or_else(|p| p.into_inner()).generation != generation {
                return Catalog::default();
            }

            let mut catalog = Catalog::default();
            for (route, result) in found {
                match result {
                    Some(Ok(models)) => catalog.models.extend(models),
                    Some(Err(warning)) => {
                        catalog.models.extend(
                            cached
                                .models
                                .iter()
                                .filter(|row| row.provider.as_deref() == Some(route.id()))
                                .cloned(),
                        );
                        catalog.warnings.push(warning);
                    }
                    None => {}
                }
            }
            catalog
        }
    }

    /// The client and routing generation in force for one route now.
    pub(crate) fn freeze_client(&self, route: Route) -> (Option<Arc<dyn Provider>>, u64) {
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (clients.entries.get(&route).cloned(), clients.generation)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .generation
    }

    pub(crate) fn stream_with(&self, chosen: Route, request: ProviderRequest) -> ProviderStream {
        request.set_route(chosen.id());
        let provider = self
            .clients
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entries
            .get(&chosen)
            .cloned();

        tracing::debug!(
            route = chosen.id(),
            available = provider.is_some(),
            "provider selected"
        );
        match provider {
            Some(provider) => provider.stream(request),
            None => error_stream(unavailable(chosen)),
        }
    }
}

/// Why a request cannot be sent, in terms the user can act on.
///
/// A route without a credential is an error, never a reason to send the same
/// model id to another provider.
fn unavailable(route: Route) -> ProviderError {
    ProviderError::Auth(route.missing_credentials_message().to_owned())
}

struct ChatGptSource {
    path: PathBuf,
    revision: String,
    proxy: ProxyPolicy,
}

#[async_trait]
impl dx_chatgpt::SubscriptionCredentials for ChatGptSource {
    async fn access_token(&self) -> Result<dx_openai::Secret, ProviderError> {
        crate::chatgpt_auth::credentials(
            self.path.clone(),
            self.revision.clone(),
            self.proxy.clone(),
        )
        .await
        .map_err(|error| ProviderError::Auth(error.to_string()))
    }
}

fn subscription_unavailable() -> ProviderError {
    ProviderError::Auth(Route::ChatGpt.missing_credentials_message().to_owned())
}

fn error_stream(error: ProviderError) -> ProviderStream {
    Box::pin(futures_util::stream::once(async move { Err(error) }))
}

/// The route the session picked, shared with the selector by reference.
///
/// `Provider::stream` takes no route, so the choice travels out of band: the
/// session updates this cell when the user picks a model, and the selector
/// reads it at request time. A request therefore always follows the selection
/// that was in force when it started.
pub(crate) type RouteCell = Arc<Mutex<Route>>;

/// A `Provider` that forwards to the routing façade with the selected route.
///
/// This is what the agent actually holds: one handle for the whole session,
/// stable across credential changes, so no request can reach a stale client.
pub(crate) struct RouteSelector {
    routing: Arc<RoutingProvider>,
    route: RouteCell,
}

impl std::fmt::Debug for RouteSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteSelector")
            .field(
                "route",
                &*self
                    .route
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()),
            )
            .finish_non_exhaustive()
    }
}

impl RouteSelector {
    pub fn new(routing: Arc<RoutingProvider>, route: RouteCell) -> Self {
        Self { routing, route }
    }

    /// Freeze the selected billing route, not the client or its credential.
    pub fn snapshot(routing: Arc<RoutingProvider>, route: &RouteCell) -> Arc<dyn Provider> {
        let choice = *route.lock().unwrap_or_else(|poison| poison.into_inner());
        Arc::new(Self::new(routing, Arc::new(Mutex::new(choice))))
    }
}

#[async_trait]
impl Provider for RouteSelector {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let catalog = self
            .routing
            .refresh(
                self.routing.cached_catalog().await,
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await;
        if catalog.models.is_empty()
            && let Some(warning) = catalog.warnings.into_iter().next()
        {
            return Err(ProviderError::Other(warning));
        }
        Ok(catalog.models)
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        let route = *self
            .route
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        self.routing.stream_with(route, request)
    }

    fn freeze(&self) -> Option<Arc<dyn Provider>> {
        let route = *self
            .route
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (client, generation) = self.routing.freeze_client(route);

        Some(Arc::new(FrozenRoute {
            route,
            client,
            generation,
            routing: Arc::clone(&self.routing),
        }))
    }
}

/// A route bound to one installed client and routing generation.
///
/// A credential or endpoint replacement increments the routing generation, so
/// this snapshot refuses every later chunk instead of sending old preparation
/// state to the replacement endpoint.
struct FrozenRoute {
    route: Route,
    client: Option<Arc<dyn Provider>>,
    generation: u64,
    routing: Arc<RoutingProvider>,
}

#[async_trait]
impl Provider for FrozenRoute {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        match &self.client {
            Some(client) if self.is_current() => client.list_models().await,
            Some(_) => Err(ProviderError::Other(
                "provider routing changed before the snapshot was used".to_owned(),
            )),
            None => Err(unavailable(self.route)),
        }
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        if !self.is_current() {
            return error_stream(ProviderError::Other(
                "provider routing changed before the snapshot was used".to_owned(),
            ));
        }
        request.set_route(self.route.id());
        match &self.client {
            Some(client) => client.stream(request),
            None => error_stream(unavailable(self.route)),
        }
    }

    fn is_current(&self) -> bool {
        self.generation == self.routing.generation()
    }
}

/// Fetch one provider's catalog, tagging each model and turning a failure into
/// a warning so the other provider's models still arrive.
async fn fetch(
    provider: Option<Arc<dyn Provider>>,
    deadline: tokio::time::Instant,
    id: &str,
) -> Option<Result<Vec<ModelInfo>, String>> {
    let provider = provider?;

    let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());

    let name = dx_core::route::display_name(id);

    Some(
        match tokio::time::timeout(timeout, provider.list_models()).await {
            Ok(Ok(models)) => Ok(models
                .into_iter()
                .map(|mut model| {
                    model.provider = Some(id.to_owned());
                    model
                })
                .collect()),
            Ok(Err(error)) => Err(format!("could not load the {name} model catalog: {error}")),
            Err(_) => Err(format!(
                "the {name} model catalog request timed out after {} ms",
                timeout.as_millis()
            )),
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::error::ProviderError;
    use dx_core::message::Message;
    use dx_core::provider::{
        CachePolicy, ModelInfo, Provider, ProviderRequest, ProviderStream, ReasoningEffort,
    };
    use futures_util::StreamExt;

    use super::{Catalog, OPENCODE_GO, Route, RouteLimits, RouteSelector, RoutingProvider};

    /// A provider that serves a fixed catalog and reports which model a stream
    /// was asked for.
    struct FakeProvider {
        models: Vec<String>,
        fail: bool,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            if self.fail {
                return Err(ProviderError::Other("catalog is down".to_owned()));
            }

            Ok(self
                .models
                .iter()
                .map(|id| ModelInfo {
                    id: id.clone(),
                    provider: None,
                    name: None,
                    context_length: None,
                    max_output_tokens: None,
                    supports_images: None,
                    supports_reasoning: None,
                    supports_parallel_tool_calls: None,
                    reasoning: None,
                    prompt_price: None,
                    completion_price: None,
                })
                .collect())
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            let model = request.model;

            Box::pin(futures_util::stream::once(async move {
                Err(ProviderError::Other(model))
            }))
        }
    }

    fn provider(models: &[&str]) -> Arc<dyn Provider> {
        Arc::new(FakeProvider {
            models: models.iter().map(|id| (*id).to_owned()).collect(),
            fail: false,
        })
    }

    async fn catalog(provider: &RoutingProvider) -> Catalog {
        provider.catalog(Duration::from_secs(1)).await
    }

    #[tokio::test]
    async fn each_model_is_tagged_with_the_provider_it_came_from() {
        let routing = RoutingProvider::from_clients(
            Some(provider(&["vendor/shared"])),
            Some(provider(&["kimi-k3"])),
        );
        let catalog = catalog(&routing).await;

        assert!(catalog.warnings.is_empty(), "{catalog:?}");
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.provider.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("vendor/shared", Some("openrouter")),
                ("kimi-k3", Some("opencode-go")),
            ]
        );
    }

    #[tokio::test]
    async fn a_duplicated_id_stays_two_rows() {
        let routing =
            RoutingProvider::from_clients(Some(provider(&["shared"])), Some(provider(&["shared"])));
        let catalog = catalog(&routing).await;
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].provider.as_deref(), Some("openrouter"));
        assert_eq!(catalog.models[1].provider.as_deref(), Some("opencode-go"));
    }

    #[tokio::test]
    async fn one_failed_catalog_warns_and_the_other_still_loads() {
        let routing = RoutingProvider::from_clients(
            Some(provider(&["vendor/shared"])),
            Some(Arc::new(FakeProvider {
                models: Vec::new(),
                fail: true,
            })),
        );
        let catalog = catalog(&routing).await;

        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "vendor/shared");
        assert_eq!(catalog.warnings.len(), 1);
        assert!(
            catalog.warnings[0].contains("OpenCode Go"),
            "{:?}",
            catalog.warnings
        );
    }

    #[tokio::test]
    async fn successful_empty_refresh_replaces_only_its_own_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let openrouter = root.path().join("openrouter.json");
        let go = root.path().join("go.json");
        let routing = RoutingProvider::from_clients(None, None);
        routing.replace(
            Route::OpenRouter,
            Some((provider(&["router-model"]), Some(openrouter.clone()))),
        );
        routing.replace(
            Route::OpencodeGo,
            Some((provider(&["go-model"]), Some(go.clone()))),
        );
        assert_eq!(catalog(&routing).await.models.len(), 2);

        // A 200 error envelope must not replace the cached snapshot with an empty list.
        use dx_http::test_support::{FakeServer, Reply};
        let server = FakeServer::start(vec![Reply::json(r#"{"error":"unavailable"}"#)]).await;
        let client =
            dx_openrouter::OpenRouterClient::with_base_url(server.base_url(), "test-key").unwrap();
        routing.replace(
            Route::OpenRouter,
            Some((Arc::new(client), Some(openrouter.clone()))),
        );
        routing.replace(Route::OpencodeGo, Some((provider(&[]), Some(go.clone()))));
        let result = routing
            .refresh(
                routing.cached_catalog().await,
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await;
        assert_eq!(
            result
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["router-model"]
        );
        assert!(result.warnings[0].contains("OpenRouter"));
        assert_eq!(
            crate::catalog_cache::load(&openrouter, Route::OpenRouter),
            Some(result.models)
        );
        assert_eq!(
            crate::catalog_cache::load(&go, Route::OpencodeGo),
            Some(vec![])
        );

        routing.replace(Route::OpenRouter, None);
        assert!(routing.cached_catalog().await.models.is_empty());
    }

    #[tokio::test]
    async fn stale_refresh_cannot_publish_after_credential_generation_changes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("snapshot.json");
        let routing = RoutingProvider::from_clients(None, None);
        routing.replace(
            Route::ChatGpt,
            Some((provider(&["old-grant-model"]), Some(path.clone()))),
        );

        let stale = routing.refresh(
            Catalog::default(),
            tokio::time::Instant::now() + Duration::from_secs(1),
        );
        routing.replace(
            Route::ChatGpt,
            Some((provider(&["new-grant-model"]), Some(path.clone()))),
        );
        assert!(stale.await.models.is_empty());
        assert!(crate::catalog_cache::load(&path, Route::ChatGpt).is_none());

        let result = catalog(&routing).await;
        assert_eq!(result.models[0].id, "new-grant-model");
        assert_eq!(routing.cached_catalog().await.models, result.models);
    }

    #[tokio::test]
    async fn a_single_key_lists_only_that_catalog() {
        let routing = RoutingProvider::from_clients(None, Some(provider(&["kimi-k3"])));
        let catalog = catalog(&routing).await;

        assert!(catalog.warnings.is_empty(), "{catalog:?}");
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].provider.as_deref(), Some("opencode-go"));
    }

    #[tokio::test]
    async fn chatgpt_duplicate_requires_an_explicit_billing_route_and_never_falls_back() {
        use futures_util::StreamExt;

        let routing = RoutingProvider::from_clients(Some(provider(&["gpt-5"])), None);
        routing.replace(Route::ChatGpt, Some((provider(&["gpt-5"]), None)));
        let merged = catalog(&routing).await;
        assert_eq!(
            merged
                .models
                .iter()
                .map(|model| model.provider.as_deref())
                .collect::<Vec<_>>(),
            [Some("openrouter"), Some("chatgpt")]
        );
        let request = ProviderRequest {
            model: "gpt-5".into(),
            system: String::new(),
            messages: vec![].into(),
            tools: vec![],
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: Default::default(),
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };
        assert!(
            matches!(routing.stream_with(Route::ChatGpt, request.clone()).next().await,
        Some(Err(ProviderError::Other(model))) if model == "gpt-5")
        );
        routing.replace(Route::ChatGpt, None);
        catalog(&routing).await;
        assert!(
            matches!(routing.stream_with(Route::ChatGpt, request).next().await,
        Some(Err(ProviderError::Auth(message))) if message.contains("ChatGPT credentials are missing"))
        );
    }

    #[test]
    fn route_ids_do_not_accept_aliases() {
        assert_eq!(Route::from_id("openrouter"), Some(Route::OpenRouter));
        assert_eq!(Route::from_id("opencode-go"), Some(Route::OpencodeGo));
        assert_eq!(Route::from_id("litellm"), Some(Route::Litellm));
        assert_eq!(Route::from_id("opencode"), None);
        assert_eq!(Route::OpenRouter.id(), "openrouter");
        assert_eq!(Route::OpencodeGo.id(), "opencode-go");
        assert_eq!(Route::Litellm.id(), "litellm");
    }

    #[test]
    fn route_ids_equal_the_shared_table_and_the_provider_crates() {
        assert_eq!(Route::ALL.map(Route::id), dx_core::route::ALL);

        // A catalog row is tagged by the provider crate that produced it and
        // filtered by `Route::id()`, so the two must spell the id the same way.
        assert_eq!(OPENCODE_GO, dx_opencode::PROVIDER_ID);
        assert_eq!(dx_core::route::CHATGPT, dx_chatgpt::PROVIDER_ID);
        assert_eq!(super::LITELLM, dx_litellm::PROVIDER_ID);
    }

    #[tokio::test]
    async fn all_routes_join_the_catalog_without_merging_duplicate_ids() {
        let routing = RoutingProvider::from_clients(Some(provider(&["shared"])), None);
        routing.replace(Route::ChatGpt, Some((provider(&["shared"]), None)));
        routing.replace(
            Route::OpencodeGo,
            Some((provider(&["shared", "go-model"]), None)),
        );

        let catalog = catalog(&routing).await;

        assert!(catalog.warnings.is_empty(), "{catalog:?}");
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.provider.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("shared", Some("openrouter")),
                ("shared", Some("opencode-go")),
                ("go-model", Some("opencode-go")),
                ("shared", Some("chatgpt")),
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_opencode_go_catalog_warns_without_touching_the_other_routes() {
        let routing = RoutingProvider::from_clients(Some(provider(&["vendor/shared"])), None);
        routing.replace(
            Route::OpencodeGo,
            Some((
                Arc::new(FakeProvider {
                    models: Vec::new(),
                    fail: true,
                }),
                None,
            )),
        );

        let catalog = catalog(&routing).await;

        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["vendor/shared"]
        );
        assert_eq!(catalog.warnings.len(), 1, "{catalog:?}");
        assert!(catalog.warnings[0].contains("OpenCode Go"), "{catalog:?}");
    }

    #[tokio::test]
    async fn a_missing_api_key_credential_never_falls_back_to_another_route() {
        use futures_util::StreamExt;

        let request = ProviderRequest {
            model: "shared".into(),
            system: String::new(),
            messages: vec![].into(),
            tools: vec![],
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: Default::default(),
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };

        for (missing, routing) in [
            (
                Route::OpenRouter,
                RoutingProvider::from_clients(None, Some(provider(&["shared"]))),
            ),
            (
                Route::OpencodeGo,
                RoutingProvider::from_clients(Some(provider(&["shared"])), None),
            ),
        ] {
            assert!(
                matches!(routing.stream_with(missing, request.clone()).next().await,
                Some(Err(ProviderError::Auth(message)))
                    if message.contains("credentials are missing")
                        && message.contains(&format!("dx login {}", missing.id()))),
                "a missing key must name its own route instead of substituting another: {missing:?}"
            );
        }
    }

    #[tokio::test]
    async fn chatgpt_usage_unavailable_never_fetches() {
        use dx_http::test_support::FakeServer;

        let loopback = FakeServer::start(vec![]).await;
        let mut settings = crate::compose::tests::settings();
        settings.openrouter_api_key = None;
        settings.proxy = dx_http::ProxyPolicy::parse(&loopback.base_url()).unwrap();

        let logged_out = RoutingProvider::new(&settings).unwrap();
        assert!(matches!(
            logged_out.usage_limits(Route::ChatGpt).await,
            RouteLimits::Unavailable(_)
        ));
        assert!(loopback.requests().is_empty());

        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let pending = crate::auth::begin_chatgpt_login(&auth_path).unwrap();
        crate::auth::finish_chatgpt_login(
            &auth_path,
            &pending,
            crate::auth::ChatGptGrant {
                client_id: "synthetic".into(),
                subject: "subject".into(),
                revision: "revision".into(),
                tokens: Some(crate::auth::ChatGptTokens {
                    access_token: dx_core::Secret::new("synthetic-access"),
                    refresh_token: dx_core::Secret::new("synthetic-refresh"),
                    scopes: Vec::new(),
                    expires_at: u64::MAX,
                }),
            },
        )
        .unwrap();
        settings.chatgpt_auth_path = Some(auth_path);

        let logged_in = RoutingProvider::new(&settings).unwrap();
        assert!(logged_in.provider_authenticated(Route::ChatGpt));
        assert!(matches!(
            logged_in.usage_limits(Route::ChatGpt).await,
            RouteLimits::Unavailable(_)
        ));
        assert!(loopback.requests().is_empty());
    }

    #[tokio::test]
    async fn an_invalid_litellm_endpoint_leaves_the_previous_client_and_url_active() {
        use dx_http::test_support::{FakeServer, Reply};

        let catalog_json = r#"{"data":[{"model_group":"vendor/old"}]}"#;
        let server = FakeServer::start(vec![Reply::json(catalog_json)]).await;
        let mut settings = crate::compose::tests::settings();
        settings.litellm_base_url = format!("{}/v1", server.base_url());
        settings.litellm_api_key = Some(dx_core::Secret::new("key"));
        settings.openrouter_api_key = None;
        let routing = RoutingProvider::new(&settings).unwrap();

        for invalid in [
            "not a url",
            "http://user:secret@gw.example.com",
            "http://gw.example.com/v1?api_key=secret",
        ] {
            let error = routing
                .set_litellm_endpoint(invalid.to_owned(), Some("new-key"))
                .expect_err("invalid endpoint is refused");
            assert!(!error.to_string().contains("secret"), "{error}");
            assert_eq!(
                routing.litellm_base_url(),
                format!("{}/v1", server.base_url())
            );
            assert!(routing.provider_authenticated(Route::Litellm));
        }

        // The original client still answers on the original endpoint.
        let found = catalog(&routing).await;
        assert!(found.warnings.is_empty(), "{found:?}");
        assert_eq!(found.models[0].id, "vendor/old");
        assert_eq!(server.requests().len(), 1);
        assert_eq!(
            server.requests()[0].authorization.as_deref(),
            Some("Bearer key")
        );
    }

    #[tokio::test]
    async fn proxy_is_retained_when_the_provider_credential_is_replaced() {
        use dx_http::test_support::{FakeServer, Reply};

        let catalog_json = r#"{"data":[{"model_group":"vendor/proxied"}]}"#;
        let origin = FakeServer::start(vec![Reply::status(500, "{}"); 2]).await;
        let proxy = FakeServer::start(vec![Reply::json(catalog_json); 2]).await;
        let mut settings = crate::compose::tests::settings();
        settings.litellm_base_url = origin.base_url();
        settings.litellm_api_key = Some(dx_core::Secret::new("key"));
        settings.openrouter_api_key = None;
        settings.proxy = dx_http::ProxyPolicy::parse(&proxy.base_url()).unwrap();
        let routing = RoutingProvider::new(&settings).unwrap();

        for credential in ["key", "replacement"] {
            if credential == "replacement" {
                routing
                    .set_credential(Route::Litellm, Some(credential))
                    .unwrap();
            }
            let found = catalog(&routing).await;
            assert!(found.warnings.is_empty(), "{found:?}");
            assert_eq!(found.models[0].id, "vendor/proxied");
        }
        let requests = proxy.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.path == format!("{}/model_group/info", origin.base_url()))
        );
        assert_eq!(requests[0].authorization.as_deref(), Some("Bearer key"));
        assert_eq!(
            requests[1].authorization.as_deref(),
            Some("Bearer replacement")
        );
        assert!(origin.requests().is_empty());
    }

    #[tokio::test]
    async fn an_opencode_go_credential_registers_only_its_own_route() {
        let root = tempfile::tempdir().unwrap();
        let routing = RoutingProvider::from_clients(Some(provider(&["vendor/shared"])), None);
        let routing = RoutingProvider {
            cache_root: Some(root.path().join("catalog")),
            ..routing
        };

        routing
            .set_credential(Route::OpencodeGo, Some("fake-go-key"))
            .expect("credential");

        assert!(routing.provider_authenticated(Route::OpencodeGo));
        assert!(routing.provider_authenticated(Route::OpenRouter));
        // Startup gates catalog discovery on any credential at all.
        assert!(routing.has_credentials());
        // A credential change only registers a client: nothing is fetched, so
        // no advisory snapshot exists yet.
        assert!(routing.cached_catalog().await.models.is_empty());

        routing
            .set_credential(Route::OpencodeGo, Some("   "))
            .expect("blank credential");

        assert!(!routing.provider_authenticated(Route::OpencodeGo));
        assert!(routing.provider_authenticated(Route::OpenRouter));
    }

    #[tokio::test]
    async fn an_opencode_go_catalog_snapshot_is_route_scoped_and_carries_no_credential() {
        let root = tempfile::tempdir().unwrap();
        let path = crate::catalog_cache::scope(
            Some(root.path()),
            Route::OpencodeGo,
            &format!("{}/v1/models", dx_opencode::DEFAULT_BASE_URL),
            "",
        )
        .expect("cache scope");
        let routing = RoutingProvider::from_clients(None, None);
        let routing = RoutingProvider {
            cache_root: Some(root.path().to_owned()),
            ..routing
        };

        routing
            .set_credential(Route::OpencodeGo, Some("fake-go-key"))
            .expect("credential");
        routing.replace(
            Route::OpencodeGo,
            Some((provider(&["go-model"]), Some(path.clone()))),
        );
        let catalog = catalog(&routing).await;

        assert_eq!(
            catalog
                .models
                .iter()
                .map(|model| (model.id.as_str(), model.provider.as_deref()))
                .collect::<Vec<_>>(),
            [("go-model", Some("opencode-go"))]
        );
        assert_eq!(
            crate::catalog_cache::load(&path, Route::OpencodeGo).map(|models| models.len()),
            Some(1)
        );
        assert_eq!(crate::catalog_cache::load(&path, Route::OpenRouter), None);

        let file = std::fs::read_to_string(&path).expect("snapshot");

        assert!(!file.contains("fake-go-key"), "{file}");
        assert!(!path.to_string_lossy().contains("fake-go-key"));
        assert!(!file.contains(dx_opencode::DEFAULT_BASE_URL), "{file}");
    }

    struct RecordingProvider {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(futures_util::stream::empty())
        }
    }

    fn stream_request() -> ProviderRequest {
        ProviderRequest {
            model: "vendor/model".to_owned(),
            system: String::new(),
            messages: Arc::new(vec![Message::user_text("hello")]),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: CachePolicy::Disable,
            automatic_retries: false,
            measurement: None,
        }
    }

    #[tokio::test]
    async fn a_frozen_route_keeps_its_client_and_rejects_a_new_generation() {
        let first_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let routing = Arc::new(RoutingProvider::from_clients(
            Some(Arc::new(RecordingProvider {
                calls: Arc::clone(&first_calls),
            })),
            None,
        ));
        let cell = Arc::new(std::sync::Mutex::new(Route::OpenRouter));
        let selector = RouteSelector::new(Arc::clone(&routing), Arc::clone(&cell));
        let frozen = selector.freeze().expect("routing freezes");
        assert!(frozen.is_current());
        let mut stream = frozen.stream(stream_request());
        while stream.next().await.is_some() {}
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        routing.replace(
            Route::OpenRouter,
            Some((
                Arc::new(RecordingProvider {
                    calls: Arc::clone(&second_calls),
                }),
                None,
            )),
        );
        assert!(!frozen.is_current());
        let mut stream = frozen.stream(stream_request());
        let mut errors = 0;
        while let Some(item) = stream.next().await {
            if item.is_err() {
                errors += 1;
            }
        }
        assert!(errors > 0, "the stale snapshot must refuse to dispatch");
        assert_eq!(first_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        let selector = RouteSelector::new(Arc::clone(&routing), cell);
        let fresh = selector.freeze().expect("routing freezes");
        assert!(fresh.is_current());
        let mut stream = fresh.stream(stream_request());
        while stream.next().await.is_some() {}
        assert_eq!(second_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
