use std::{
    fmt::{Debug, Formatter},
    sync::Arc,
    time::Duration,
};

use crate::api::bindings::{self, DetailedHost, HostOwner, HostState, PairStatus, UndetailedHost};
use actix_web::web::Bytes;
use moonlight_common::{
    crypto::rustcrypto::RustCryptoBackend,
    error::Error as MoonlightError,
    high::tokio::MoonlightHost,
    http::{
        ClientIdentifier, ClientSecret, ServerIdentifier,
        pair::{PairPin, PairingCryptoBackend},
        server_info::ServerInfoResponse,
    },
};
use tracing::info;

use crate::app::{
    AppError, AppInner, AppRef, RequestClient,
    discover::scan_networks,
    guest::guest_expiry,
    power::{
        HostSessionGuard, PowerCommand, StreamActivityGuard, agent_open_stream, agent_request,
        agent_request_bytes, agent_request_waiting, agent_request_with_body, send_magic_packet,
        send_power_command, wait_for_previous_session,
    },
    storage::{StorageHost, StorageHostModify, StorageHostPairInfo},
    user::{AuthenticatedUser, RoleType, UserId},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostId(pub u32);

/// The displays each pc reported last time, so every browser knows them while the pc is off
/// (Starlight Streams)
const DISPLAYS_CACHE_FILE: &str = "server/displays-cache.json";
static DISPLAYS_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u32, Vec<bindings::HostDisplay>>>,
> = std::sync::LazyLock::new(|| {
    std::sync::Mutex::new(
        std::fs::read_to_string(DISPLAYS_CACHE_FILE)
            .ok()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
    )
});

pub struct Host {
    pub(super) app: AppRef,
    pub(super) id: HostId,
    pub(super) cache_storage: Option<StorageHost>,
    pub(super) cache_host_info: Option<(UserId, ServerInfoResponse)>,
}

impl Debug for Host {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.id)
    }
}

// TODO: replace this by the moonlight common rust app id
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AppId(pub u32);

impl From<AppId> for moonlight_common::AppId {
    fn from(value: AppId) -> Self {
        Self(value.0)
    }
}

pub struct App {
    pub id: AppId,
    pub title: String,
    pub is_hdr_supported: bool,
}

impl From<moonlight_common::App> for App {
    fn from(value: moonlight_common::App) -> Self {
        Self {
            id: AppId(value.id.0),
            title: value.title,
            is_hdr_supported: value.is_hdr_supported,
        }
    }
}
impl From<App> for bindings::App {
    fn from(value: App) -> Self {
        Self {
            app_id: value.id.0,
            title: value.title,
            is_hdr_supported: value.is_hdr_supported,
        }
    }
}

impl Host {
    #[allow(dead_code)]
    pub fn id(&self) -> HostId {
        self.id
    }

    async fn can_use(&self, user: &mut AuthenticatedUser) -> Result<(), AppError> {
        let owner = self.owner().await?;
        if owner.is_none()
            || owner == Some(user.id())
            || matches!(user.role().await?.ty().await?, RoleType::Admin)
        {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }

    pub async fn modify(
        &mut self,
        user: &mut AuthenticatedUser,
        modify: StorageHostModify,
    ) -> Result<(), AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        self.cache_storage = None;

        app.storage.modify_host(self.id, modify).await?;

        Ok(())
    }

    pub async fn owner(&self) -> Result<Option<UserId>, AppError> {
        let app = self.app.access()?;

        let host = self.storage_host(&app).await?;

        Ok(host.owner)
    }
    async fn owner_info(
        &self,
        user: &AuthenticatedUser,
        this: &StorageHost,
    ) -> Result<HostOwner, AppError> {
        Ok(match this.owner {
            None => HostOwner::Global,
            Some(user_id) if user.id() == user_id => HostOwner::ThisUser,
            _ => unreachable!(),
        })
    }

    pub async fn undetailed_host_cached(
        &self,
        user: &mut AuthenticatedUser,
    ) -> Result<UndetailedHost, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;
        let owner = self.owner_info(user, &storage).await?;

        Ok(UndetailedHost {
            host_id: storage.id.0,
            name: storage.cache.name,
            owner,
            paired: if storage.pair_info.is_some() {
                PairStatus::Paired
            } else {
                PairStatus::NotPaired
            },
            server_state: None,
        })
    }

    async fn use_request_client<R>(
        &mut self,
        app: &AppInner,
        user: &mut AuthenticatedUser,
        // app, https_capable, client, host, port, client_info
        f: impl AsyncFnOnce(&mut Self, &Arc<MoonlightHost<RequestClient>>) -> R,
    ) -> Result<R, AppError> {
        let user_unique_id = user.host_unique_id().await?;
        let host_data = self.storage_host(app).await?;

        // TODO: put this globally somewhere and retrieve it?
        let host = MoonlightHost::<RequestClient>::new(
            host_data.address.clone(),
            host_data.http_port,
            Some(user_unique_id),
        )?;

        if let Some(pair_info) = host_data.pair_info {
            let identity = host
                .set_identity(
                    ClientIdentifier::from_pem(pair_info.client_certificate),
                    ClientSecret::from_pem(pair_info.client_private_key),
                    ServerIdentifier::from_pem(pair_info.server_certificate),
                )
                .await;
            match identity {
                // Starlight Streams: the identity is set before it asks the pc for its info, so
                // when only that failed (the pc is off), the pc shows as offline instead of an error
                Ok(())
                | Err(MoonlightError::ConnectionFailed | MoonlightError::ConnectionTimeout) => {}
                Err(err) => return Err(err.into()),
            }
        }

        Ok(f(self, &Arc::new(host)).await)
    }

    pub async fn use_host(
        &mut self,
        user: &mut AuthenticatedUser,
    ) -> Result<Arc<MoonlightHost<RequestClient>>, AppError> {
        let app = self.app.access()?;

        let client = self
            .use_request_client(&app, user, async |_this, client| client.clone())
            .await?;

        Ok(client)
    }

    async fn storage_host(&self, app: &AppInner) -> Result<StorageHost, AppError> {
        if let Some(host) = self.cache_storage.as_ref() {
            return Ok(host.clone());
        }

        app.storage.get_host(self.id).await
    }

    fn is_offline<T>(&self, result: Result<T, MoonlightError>) -> Result<Option<T>, AppError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(MoonlightError::ConnectionFailed | MoonlightError::ConnectionTimeout) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
    // None = Offline
    async fn host_info(
        &mut self,
        app: &AppInner,
        user: &mut AuthenticatedUser,
    ) -> Result<Option<ServerInfoResponse>, AppError> {
        let user_id = user.id();

        if let Some((cache_user_id, cache)) = self.cache_host_info.as_ref()
            && *cache_user_id == user_id
        {
            return Ok(Some(cache.clone()));
        }

        for attempt in 0..2 {
            let result = self
                .use_request_client(app, user, async |this, host| {
                    let info = match this.is_offline(host.server_info().await) {
                        Ok(Some(value)) => value,
                        err => return err,
                    };

                    this.cache_host_info = Some((user_id, info.clone()));

                    Ok(Some(info))
                })
                .await?;

            // Not at its address (offline, or the address no longer works at all, e.g. "network
            // unreachable" after the cable moved): it may have moved. Asked again at the new address
            if attempt == 0 && !matches!(result, Ok(Some(_))) && self.find_moved(app, user).await? {
                continue;
            }
            return result;
        }
        Ok(None)
    }

    /// Starlight Streams: the pc may have a new address, e.g. after moving its cable from the Pi to
    /// a switch or the router (or back). Looks for it by name on the Pi's networks and saves the
    /// new address. At most every 2 minutes per pc (a pc that is off isn't found either).
    async fn find_moved(
        &mut self,
        app: &AppInner,
        user: &mut AuthenticatedUser,
    ) -> Result<bool, AppError> {
        static LAST_SEARCH: std::sync::LazyLock<
            std::sync::Mutex<std::collections::HashMap<u32, std::time::Instant>>,
        > = std::sync::LazyLock::new(Default::default);
        {
            let Ok(mut last) = LAST_SEARCH.lock() else {
                return Ok(false);
            };
            if last
                .get(&self.id.0)
                .is_some_and(|time| time.elapsed() < Duration::from_secs(120))
            {
                return Ok(false);
            }
            last.insert(self.id.0, std::time::Instant::now());
        }

        let storage = self.storage_host(app).await?;
        if storage.cache.name.is_empty() {
            return Ok(false);
        }
        let unique_id = user.host_unique_id().await?;
        let moved = scan_networks(unique_id, storage.http_port)
            .await
            .into_iter()
            .find(|(address, info)| {
                info.host_name == storage.cache.name && *address != storage.address
            });
        let Some((address, _)) = moved else {
            return Ok(false);
        };

        info!("{} moved to {address}", storage.cache.name);
        app.storage
            .modify_host(
                self.id,
                StorageHostModify {
                    address: Some(address),
                    ..Default::default()
                },
            )
            .await?;
        self.cache_storage = None;
        Ok(true)
    }

    pub async fn undetailed_host(
        &mut self,
        user: &mut AuthenticatedUser,
    ) -> Result<UndetailedHost, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;
        let owner = self.owner_info(user, &storage).await?;

        match self.host_info(&app, user).await {
            Ok(Some(info)) => Ok(UndetailedHost {
                host_id: self.id.0,
                name: info.host_name,
                owner,
                paired: PairStatus::from_paired(info.paired),
                server_state: Some(HostState::from(info.state)),
            }),
            Ok(None) => {
                let host = self.storage_host(&app).await?;

                let paired = if host.pair_info.is_some() {
                    PairStatus::Paired
                } else {
                    PairStatus::NotPaired
                };

                Ok(UndetailedHost {
                    host_id: self.id.0,
                    name: host.cache.name,
                    owner,
                    paired,
                    server_state: None,
                })
            }
            Err(err) => Err(err),
        }
    }
    pub async fn detailed_host(
        &mut self,
        user: &mut AuthenticatedUser,
    ) -> Result<DetailedHost, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let owner = self
            .owner_info(user, &self.storage_host(&app).await?)
            .await?;

        let info = self.host_info(&app, user).await;
        // (after: it may have found the pc at a new address)
        let storage = self.storage_host(&app).await?;
        match info {
            Ok(Some(info)) => Ok(DetailedHost {
                host_id: self.id.0,
                owner,
                name: info.host_name,
                paired: PairStatus::from_paired(info.paired),
                server_state: Some(HostState::from(info.state)),
                address: storage.address,
                http_port: storage.http_port,
                https_port: info.https_port,
                external_port: info.external_port,
                version: info.app_version.to_string(),
                gfe_version: info.gfe_version,
                unique_id: info.unique_id.to_string(),
                mac: info.mac.map(|mac| mac.to_string()),
                local_ip: info.local_ip.to_string(),
                current_game: info.current_game,
                max_luma_pixels_hevc: info.max_luma_pixels_hevc,
                server_codec_mode_support: info.server_codec_mode_support.bits(),
            }),
            Ok(None) => {
                let paired = if storage.pair_info.is_some() {
                    PairStatus::Paired
                } else {
                    PairStatus::NotPaired
                };

                Ok(DetailedHost {
                    host_id: self.id.0,
                    owner,
                    name: storage.cache.name,
                    paired,
                    server_state: None,
                    address: storage.address,
                    http_port: storage.http_port,
                    https_port: 0,
                    external_port: None,
                    version: "Offline".to_string(),
                    gfe_version: "Offline".to_string(),
                    unique_id: "Offline".to_string(),
                    mac: storage.cache.mac.map(|mac| mac.to_string()),
                    local_ip: "Offline".to_string(),
                    current_game: 0,
                    max_luma_pixels_hevc: 0,
                    server_codec_mode_support: 0,
                })
            }
            Err(err) => Err(err),
        }
    }

    #[allow(dead_code)]
    pub async fn is_paired(
        &mut self,
        user: &mut AuthenticatedUser,
    ) -> Result<PairStatus, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        match self.host_info(&app, user).await? {
            Some(info) => Ok(PairStatus::from_paired(info.paired)),
            None => Ok(PairStatus::NotPaired),
        }
    }

    pub async fn pair(
        &mut self,
        user: &mut AuthenticatedUser,
        pin: PairPin,
    ) -> Result<(), AppError> {
        self.can_use(user).await?;

        let user_id = user.id();
        let app = self.app.access()?;

        let info = self
            .host_info(&app, user)
            .await?
            .ok_or(AppError::HostNotFound)?;

        if info.paired {
            return Err(AppError::HostPaired);
        }

        let device_name = app.config.moonlight.pair_device_name.clone();

        let modify = self
            .use_request_client(&app, user, async |this, host| {
                let (client_identifier, client_secret) =
                    RustCryptoBackend.generate_client_identity()?;

                // Store pair info
                host.pair(
                    &client_identifier,
                    &client_secret,
                    device_name,
                    pin,
                    RustCryptoBackend,
                )
                .await?;
                let info = host.server_info().await?;

                let host_name = info.host_name.clone();
                let mac = info.mac;

                this.cache_host_info = Some((user_id, info.clone()));

                let Some((_, _, server_identifier)) = host.identity().await else {
                    unreachable!()
                };

                Ok::<_, AppError>(StorageHostModify {
                    pair_info: Some(Some(StorageHostPairInfo {
                        client_certificate: client_identifier.to_pem(),
                        client_private_key: client_secret.to_pem(),
                        server_certificate: server_identifier.to_pem(),
                    })),
                    cache_name: Some(host_name),
                    cache_mac: Some(mac),
                    ..Default::default()
                })
            })
            .await??;

        self.modify(user, modify).await
    }

    pub async fn wake(&self, user: &mut AuthenticatedUser) -> Result<(), AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;

        if let Some(mac) = storage.cache.mac {
            send_magic_packet(mac, &storage.address).await
        } else {
            Err(AppError::HostNotFound)
        }
    }

    /// Asks the Starlight power agent on the host pc to shut the pc down or put it to sleep.
    pub async fn power_command(
        &self,
        user: &mut AuthenticatedUser,
        command: PowerCommand,
    ) -> Result<(), AppError> {
        self.can_use(user).await?;

        // Guests may play, but not turn off the pc
        if guest_expiry(&user.storage_user().await?.name).is_some() {
            return Err(AppError::Forbidden);
        }

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;

        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        send_power_command(&storage.address, config.power_agent_port, token, command).await
    }

    /// The displays of the host pc, as reported by the Starlight power agent
    pub async fn displays(
        &self,
        user: &mut AuthenticatedUser,
    ) -> Result<Vec<bindings::HostDisplay>, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;

        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        // Empty when nobody is logged in on the pc, and unreachable while it's off
        let reported = agent_request(
            &storage.address,
            config.power_agent_port,
            token,
            "GET",
            "/displays",
        )
        .await
        .ok()
        .and_then(|body| serde_json::from_str::<Vec<bindings::HostDisplay>>(&body).ok())
        .filter(|displays| !displays.is_empty());

        let mut cache = DISPLAYS_CACHE.lock().expect("displays cache lock");
        if let Some(displays) = reported {
            if cache.get(&self.id.0) != Some(&displays) {
                cache.insert(self.id.0, displays.clone());
                if let Ok(json) = serde_json::to_string(&*cache) {
                    let _ = std::fs::write(DISPLAYS_CACHE_FILE, json);
                }
            }
            return Ok(displays);
        }

        Ok(cache.get(&self.id.0).cloned().unwrap_or_default())
    }

    /// Starlight Streams: clipboard sync, passed to the power agent ("/clipboard", "/clipboard/image",
    /// "/clipboard/state"; GET reads, POST sets with the body). Also the pc's notifications
    /// ("/notifications")
    pub async fn clipboard(
        &self,
        user: &mut AuthenticatedUser,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;
        let storage = self.storage_host(&app).await?;
        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        agent_request_with_body(
            &storage.address,
            config.power_agent_port,
            token,
            method,
            path,
            body,
        )
        .await
    }

    /// Starlight Streams: a request to the power agent that may take up to `wait` (the Claude
    /// connector: commands, screenshots, keys and clicks on the pc)
    pub async fn agent_call(
        &self,
        user: &mut AuthenticatedUser,
        method: &str,
        path: &str,
        body: &[u8],
        wait: Duration,
    ) -> Result<Vec<u8>, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;
        let storage = self.storage_host(&app).await?;
        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        agent_request_waiting(
            &storage.address,
            config.power_agent_port,
            token,
            method,
            path,
            body,
            wait,
        )
        .await
    }

    /// Starlight Streams: a connection to the power agent for the microphone (raw sound, see
    /// starlight-power-agent "POST /mic")
    pub async fn open_mic(
        &self,
        user: &mut AuthenticatedUser,
    ) -> Result<tokio::net::TcpStream, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;
        let storage = self.storage_host(&app).await?;
        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        agent_open_stream(&storage.address, config.power_agent_port, token, "/mic").await
    }

    /// A small screenshot of a display of the pc (jpeg), for the display overview in the stream
    pub async fn display_thumbnail(
        &self,
        user: &mut AuthenticatedUser,
        index: u32,
    ) -> Result<Vec<u8>, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;

        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        agent_request_bytes(
            &storage.address,
            config.power_agent_port,
            token,
            "GET",
            &format!("/thumbnail?index={index}"),
        )
        .await
    }

    /// Whether the host pc is logged in and locked, as reported by the Starlight power agent
    pub async fn session(
        &self,
        user: &mut AuthenticatedUser,
    ) -> Result<bindings::GetHostSessionResponse, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let storage = self.storage_host(&app).await?;

        let config = &app.config.moonlight;
        let token = config.power_agent_token.as_deref().unwrap_or_default();

        let body = agent_request(
            &storage.address,
            config.power_agent_port,
            token,
            "GET",
            "/session",
        )
        .await?;

        serde_json::from_str(&body).map_err(|_| AppError::BadRequest)
    }

    /// The pc was unlocked for the running stream: lock it again when the last stream ends
    pub async fn mark_unlocked(&self, user: &mut AuthenticatedUser) -> Result<(), AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;
        app.host_activity.mark_unlocked(self.id);

        Ok(())
    }

    /// Marks this host as streaming until the returned guard is dropped (used for auto shutdown).
    pub fn stream_activity(&self) -> Result<StreamActivityGuard, AppError> {
        StreamActivityGuard::new(self.app.clone(), self.id)
    }

    /// Waits until an earlier stream to this host is closed, then marks a new one as open until the
    /// returned guard is dropped (keep it alive as long as the connection to Sunshine).
    pub async fn open_session(&self) -> Result<HostSessionGuard, AppError> {
        wait_for_previous_session(&self.app, self.id).await;
        HostSessionGuard::new(self.app.clone(), self.id)
    }

    pub async fn list_apps(&mut self, user: &mut AuthenticatedUser) -> Result<Vec<App>, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        self.use_request_client(&app, user, async |_this, host| {
            let apps = host.app_list().await?;

            let apps = apps.into_iter().map(App::from).collect::<Vec<_>>();

            Ok(apps)
        })
        .await?
    }
    pub async fn app_image(
        &mut self,
        user: &mut AuthenticatedUser,
        app_id: AppId,
        force_refresh: bool,
    ) -> Result<Bytes, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        let cache_key = (user.id(), self.id, app_id);
        if !force_refresh {
            {
                let app_images = app.app_image_cache.read().await;
                if let Some(app_image) = app_images.get(&cache_key) {
                    return Ok(app_image.clone());
                }
            }
        }

        let app_image = self
            .use_request_client(&app, user, async |_this, host| {
                let image = host.request_app_image(app_id.into()).await?;

                Ok::<_, AppError>(image)
            })
            .await??;
        let app_image = Bytes::from_owner(app_image);

        {
            let mut app_images = app.app_image_cache.write().await;
            app_images.insert(cache_key, app_image.clone());
        }

        Ok(app_image)
    }

    pub async fn cancel_app(&mut self, user: &mut AuthenticatedUser) -> Result<bool, AppError> {
        self.can_use(user).await?;

        let app = self.app.access()?;

        self.use_request_client(&app, user, async |_this, host| {
            let success = host.cancel().await?;

            Ok(success)
        })
        .await?
    }

    pub async fn delete(self, user: &mut AuthenticatedUser) -> Result<(), AppError> {
        let app = self.app.access()?;

        let host = app.storage.get_host(self.id).await?;

        if host.owner == Some(user.id())
            || matches!(user.role().await?.ty().await?, RoleType::Admin)
        {
            {
                let mut app_images = app.app_image_cache.write().await;
                app_images.retain(|(_, host_id, _), _| *host_id != self.id);
            }

            drop(app);
            self.delete_no_auth().await
        } else {
            Err(AppError::Forbidden)
        }
    }
    pub async fn delete_no_auth(self) -> Result<(), AppError> {
        let app = self.app.access()?;

        app.storage.remove_host(self.id).await?;

        Ok(())
    }
}
