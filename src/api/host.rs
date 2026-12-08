use crate::api::bindings::{
    DeleteHostQuery, GetHostDisplaysResponse, GetHostQuery, GetHostResponse,
    GetHostSessionResponse, GetHostsResponse, PatchHostRequest, PostCancelRequest,
    PostCancelResponse, PostHostRequest, PostHostResponse, PostPairRequest, PostPairResponse1,
    PostPairResponse2, PostWakeUpRequest, UndetailedHost,
};
use actix_web::{
    HttpResponse, delete, get, patch, post,
    rt::spawn,
    web::{Data, Json, Query},
};
use futures::future::try_join_all;
use moonlight_common::{crypto::rustcrypto::RustCryptoBackend, http::pair::PairPin};
use tracing::warn;

use crate::{
    api::response_streaming::StreamedResponse,
    app::{
        App, AppError,
        host::HostId,
        power::PowerCommand,
        storage::StorageHostModify,
        user::{AuthenticatedUser, RoleType, UserId},
    },
};

#[get("/hosts")]
async fn list_hosts(
    mut user: AuthenticatedUser,
) -> Result<StreamedResponse<GetHostsResponse, UndetailedHost>, AppError> {
    let (mut stream_response, stream_sender) =
        StreamedResponse::new(GetHostsResponse { hosts: Vec::new() });

    let hosts = user.hosts().await?;

    // Try join all because storage should always work, the actual host info will be send using response streaming
    let undetailed_hosts = try_join_all(hosts.into_iter().map(move |mut host| {
        let mut user = user.clone();
        let stream_sender = stream_sender.clone();

        async move {
            // First query db
            let undetailed_cache = host.undetailed_host_cached(&mut user).await;

            // Then send http request now
            let mut user = user.clone();

            spawn(async move {
                let undetailed = match host.undetailed_host(&mut user).await {
                    Ok(value) => value,
                    Err(err) => {
                        warn!("Failed to get undetailed host of {host:?}: {err}");
                        return;
                    }
                };

                if let Err(err) = stream_sender.send(undetailed).await {
                    warn!(
                        "Failed to send back undetailed host data using response streaming: {err}"
                    );
                }
            });

            undetailed_cache
        }
    }))
    .await?;

    stream_response.set_initial(GetHostsResponse {
        hosts: undetailed_hosts,
    });

    Ok(stream_response)
}

#[get("/host")]
async fn get_host(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<Json<GetHostResponse>, AppError> {
    let host_id = HostId(query.host_id);

    let mut host = user.host(host_id).await?;

    let detailed = host.detailed_host(&mut user).await?;

    Ok(Json(GetHostResponse { host: detailed }))
}

#[post("/host")]
async fn post_host(
    app: Data<App>,
    mut user: AuthenticatedUser,
    Json(request): Json<PostHostRequest>,
) -> Result<Json<PostHostResponse>, AppError> {
    let mut host = user
        .host_add(
            request.address,
            request
                .http_port
                .unwrap_or(app.config().moonlight.default_http_port),
        )
        .await?;

    Ok(Json(PostHostResponse {
        host: host.detailed_host(&mut user).await?,
    }))
}

#[patch("/host")]
async fn patch_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PatchHostRequest>,
) -> Result<HttpResponse, AppError> {
    let host_id = HostId(request.host_id);

    let mut host = user.host(host_id).await?;

    let mut modify = StorageHostModify::default();

    let mut role = user.role().await?;
    if request.change_owner {
        match role.ty().await? {
            RoleType::Admin => {
                modify.owner = Some(request.owner.map(UserId));
            }
            RoleType::User => {
                return Err(AppError::Forbidden);
            }
        }
    }

    host.modify(&mut user, modify).await?;

    Ok(HttpResponse::Ok().finish())
}

#[delete("/host")]
async fn delete_host(
    mut user: AuthenticatedUser,
    Query(query): Query<DeleteHostQuery>,
) -> Result<HttpResponse, AppError> {
    let host_id = HostId(query.host_id);

    user.host_delete(host_id).await?;

    Ok(HttpResponse::Ok().finish())
}

#[post("/pair")]
async fn pair_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PostPairRequest>,
) -> Result<StreamedResponse<PostPairResponse1, PostPairResponse2>, AppError> {
    let host_id = HostId(request.host_id);

    let mut host = user.host(host_id).await?;

    let pin = PairPin::new_random(&RustCryptoBackend)?;

    let (stream_response, stream_sender) =
        StreamedResponse::new(PostPairResponse1::Pin(pin.to_string()));

    spawn(async move {
        let result = host.pair(&mut user, pin).await;

        let result = match result {
            Ok(()) => host.detailed_host(&mut user).await,
            Err(err) => Err(err),
        };

        match result {
            Ok(detailed_host) => {
                if let Err(err) = stream_sender
                    .send(PostPairResponse2::Paired(detailed_host))
                    .await
                {
                    warn!("Failed to send pair success: {err}");
                }
            }
            Err(err) => {
                warn!("Failed to pair host: {err}");
                if let Err(err) = stream_sender.send(PostPairResponse2::PairError).await {
                    warn!("Failed to send pair failure: {err}");
                }
            }
        }
    });

    Ok(stream_response)
}

#[post("/host/wake")]
async fn wake_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PostWakeUpRequest>,
) -> Result<HttpResponse, AppError> {
    let host_id = HostId(request.host_id);

    let host = user.host(host_id).await?;

    host.wake(&mut user).await?;

    Ok(HttpResponse::Ok().finish())
}

#[post("/host/shutdown")]
async fn shutdown_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PostWakeUpRequest>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(request.host_id)).await?;

    host.power_command(&mut user, PowerCommand::Shutdown)
        .await?;

    Ok(HttpResponse::Ok().finish())
}

#[post("/host/sleep")]
async fn sleep_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PostWakeUpRequest>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(request.host_id)).await?;

    host.power_command(&mut user, PowerCommand::Sleep).await?;

    Ok(HttpResponse::Ok().finish())
}

#[get("/host/displays")]
async fn host_displays(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<Json<GetHostDisplaysResponse>, AppError> {
    let host = user.host(HostId(query.host_id)).await?;

    let displays = host.displays(&mut user).await?;

    Ok(Json(GetHostDisplaysResponse { displays }))
}

#[derive(serde::Deserialize)]
struct DisplayThumbnailQuery {
    host_id: u32,
    index: u32,
}

/// Starlight Streams: clipboard sync, the pc's clipboard text
#[get("/host/clipboard")]
async fn get_host_clipboard(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;
    let text = host.clipboard(&mut user, "GET", "/clipboard", &[]).await?;

    Ok(HttpResponse::Ok()
        .content_type("text/plain; charset=utf-8")
        .insert_header(("Cache-Control", "no-store"))
        .body(text))
}

/// Starlight Streams: clipboard sync, what's on the pc's clipboard ("<number> <text|image|other>")
#[get("/host/clipboard/state")]
async fn get_host_clipboard_state(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;
    let state = host
        .clipboard(&mut user, "GET", "/clipboard/state", &[])
        .await?;

    Ok(HttpResponse::Ok()
        .content_type("text/plain; charset=utf-8")
        .insert_header(("Cache-Control", "no-store"))
        .body(state))
}

/// Starlight Streams: clipboard sync, the image on the pc's clipboard (png)
#[get("/host/clipboard/image")]
async fn get_host_clipboard_image(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;
    let png = host
        .clipboard(&mut user, "GET", "/clipboard/image", &[])
        .await?;
    if png.is_empty() {
        return Ok(HttpResponse::NoContent().finish());
    }

    Ok(HttpResponse::Ok()
        .content_type("image/png")
        .insert_header(("Cache-Control", "no-store"))
        .body(png))
}

/// Starlight Streams: clipboard sync, puts an image (png body, up to 20 MB) on the pc's clipboard
#[post("/host/clipboard/image")]
async fn post_host_clipboard_image(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
    mut body: actix_web::web::Payload,
) -> Result<HttpResponse, actix_web::Error> {
    use futures::StreamExt;

    const MAX_BYTES: usize = 20_000_000;
    let mut png = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if png.len() + chunk.len() > MAX_BYTES {
            return Ok(HttpResponse::PayloadTooLarge().finish());
        }
        png.extend_from_slice(&chunk);
    }

    let host = user.host(HostId(query.host_id)).await?;
    host.clipboard(&mut user, "POST", "/clipboard/image", &png)
        .await?;

    Ok(HttpResponse::Ok().finish())
}

/// Starlight Streams: the pc's newest notifications (Discord, Steam, ...), for the browser
#[get("/host/notifications")]
async fn get_host_notifications(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;
    let list = host
        .clipboard(&mut user, "GET", "/notifications", &[])
        .await?;

    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .insert_header(("Cache-Control", "no-store"))
        .body(list))
}

/// Starlight Streams: clipboard sync, sets the pc's clipboard (the text as body)
#[post("/host/clipboard")]
async fn post_host_clipboard(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
    text: String,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;
    host.clipboard(&mut user, "POST", "/clipboard", text.as_bytes())
        .await?;

    Ok(HttpResponse::Ok().finish())
}

/// Starlight Streams: the microphone. The browser sends raw sound (16 bit, 48 kHz, mono) over a web
/// socket; it goes straight on to the power agent, which plays it into "Starlight Mic" on the pc.
#[get("/host/mic")]
async fn host_mic(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
    request: actix_web::HttpRequest,
    body: actix_web::web::Payload,
) -> Result<HttpResponse, actix_web::Error> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let host = user.host(HostId(query.host_id)).await?;
    let mut agent = host.open_mic(&mut user).await?;

    let (response, session, mut messages) = actix_ws::handle(&request, body)?;
    spawn(async move {
        while let Some(Ok(message)) = messages.next().await {
            match message {
                actix_ws::Message::Binary(sound) => {
                    if agent.write_all(&sound).await.is_err() {
                        break;
                    }
                }
                actix_ws::Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = session.close(None).await;
    });

    Ok(response)
}

/// A small screenshot of a display of the pc (Starlight Streams display overview)
#[get("/host/display-thumbnail")]
async fn host_display_thumbnail(
    mut user: AuthenticatedUser,
    Query(query): Query<DisplayThumbnailQuery>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(query.host_id)).await?;

    let jpeg = host.display_thumbnail(&mut user, query.index).await?;

    Ok(HttpResponse::Ok()
        .content_type("image/jpeg")
        .insert_header(("Cache-Control", "no-store"))
        .body(jpeg))
}

#[get("/host/session")]
async fn host_session(
    mut user: AuthenticatedUser,
    Query(query): Query<GetHostQuery>,
) -> Result<Json<GetHostSessionResponse>, AppError> {
    let host = user.host(HostId(query.host_id)).await?;

    Ok(Json(host.session(&mut user).await?))
}

/// The browser unlocked the pc for a stream: lock it again when the stream ends
#[post("/host/unlocked")]
async fn host_unlocked(
    mut user: AuthenticatedUser,
    Json(request): Json<PostWakeUpRequest>,
) -> Result<HttpResponse, AppError> {
    let host = user.host(HostId(request.host_id)).await?;

    host.mark_unlocked(&mut user).await?;

    Ok(HttpResponse::Ok().finish())
}

#[post("/host/cancel")]
pub async fn cancel_host(
    mut user: AuthenticatedUser,
    Json(request): Json<PostCancelRequest>,
) -> Result<Json<PostCancelResponse>, AppError> {
    let host_id = HostId(request.host_id);

    let mut host = user.host(host_id).await?;

    host.cancel_app(&mut user).await?;

    Ok(Json(PostCancelResponse { success: true }))
}
