use crate::api::Api;
use crate::overseer::ZapStreamOverseer;
use crate::settings::Settings;
use crate::websocket_metrics::WebSocketMetricsServer;
use anyhow::Result;
use axum::Router;
use clap::Parser;
use config::Config;
use ffmpeg_rs_raw::ffmpeg_sys_the_third::{
    AVCodecID, av_hwdevice_get_type_name, av_log_set_callback, av_version_info,
    avcodec_find_decoder,
};
use ffmpeg_rs_raw::{Decoder, ffmpeg_sys_the_third, rstr};
use payments_rs::lightning::setup_crypto_provider;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::{error, info, warn};
use zap_stream::admin_api::ZapStreamAdminApiImpl;
use zap_stream::http::{IndexRouter, MultiTrackRouter, ThumbServer, ZapRouter};
use zap_stream::multitrack::{MultiTrackEngine, MultiTrackEngineConfig};
use zap_stream::payments::PaymentHandler;
use zap_stream_api_common::{AxumAdminApi, AxumApi};
use zap_stream_core::metrics::PipelineMetrics;
use zap_stream_core::overseer::Overseer;
use zap_stream_core::pipeline::try_create_listener;

mod api;
#[cfg(feature = "pipeline")]
mod overseer;
mod settings;
mod websocket_metrics;

#[derive(Parser, Debug)]
#[clap(version, about)]
struct Args {
    /// Reconcile expired-but-unpaid invoices against the (NWC) wallet, then exit.
    /// Use this to recover payments stranded by a payment-backend outage.
    #[clap(long)]
    reconcile_payments: bool,
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_arch = "aarch64")))]
type VaList = ffmpeg_sys_the_third::va_list;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
type VaList = *mut ffmpeg_sys_the_third::__va_list_tag;
#[cfg(target_os = "android")]
type VaList = [u64; 4];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn av_log_redirect(
    av_class: *mut libc::c_void,
    level: libc::c_int,
    fmt: *const libc::c_char,
    args: VaList,
) {
    unsafe {
        use ffmpeg_sys_the_third::*;
        let mut buf: [u8; 1024] = [0; 1024];
        let mut prefix: libc::c_int = 1;
        av_log_format_line(
            av_class,
            level,
            fmt,
            args,
            buf.as_mut_ptr() as *mut libc::c_char,
            1024,
            ptr::addr_of_mut!(prefix),
        );
        // Find the null terminator to avoid logging trailing null bytes
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let msg = String::from_utf8_lossy(&buf[..len]).trim_end().to_string();
        match level {
            AV_LOG_DEBUG => {
                tracing::debug!(target: "ffmpeg", "{}", msg)
            }
            AV_LOG_WARNING => {
                tracing::warn!(target: "ffmpeg", "{}", msg)
            }
            AV_LOG_INFO => {
                tracing::info!(target: "ffmpeg", "{}", msg)
            }
            AV_LOG_ERROR | AV_LOG_PANIC | AV_LOG_FATAL => {
                tracing::error!(target: "ffmpeg", "{}", msg)
            }
            _ => tracing::trace!(target: "ffmpeg", "{}", msg),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    let args = Args::parse();

    info!("Starting zap-stream");

    // Initialize prometheus metrics
    if let Err(e) = PipelineMetrics::init_global() {
        warn!("Failed to initialize pipeline metrics: {}", e);
    }

    setup_crypto_provider();

    unsafe {
        av_log_set_callback(Some(av_log_redirect));
        info!("FFMPEG version={}", rstr!(av_version_info()));

        let mut has_hw_accel = false;
        let decoder = Decoder::new();
        let h264_codec = avcodec_find_decoder(AVCodecID::H264);
        for hw in decoder.list_supported_hw_accel(h264_codec) {
            let device = av_hwdevice_get_type_name(hw);
            info!("Supported HW accel=h264_{}", rstr!(device));
            has_hw_accel = true;
        }
        let h265_codec = avcodec_find_decoder(AVCodecID::HEVC);
        for hw in decoder.list_supported_hw_accel(h265_codec) {
            let device = av_hwdevice_get_type_name(hw);
            info!("Supported HW accel=h265_{}", rstr!(device));
            has_hw_accel = true;
        }

        if !has_hw_accel {
            warn!(
                "No hardware acceleration detected, transcoding will be done entirely by the CPU!"
            );
        }
    }

    let mut builder = Config::builder()
        .add_source(config::File::with_name("config.yaml"))
        .add_source(config::Environment::with_prefix("APP"));
    #[cfg(debug_assertions)]
    {
        builder = builder.add_source(config::File::with_name("config.dev.yaml").required(false));
    }
    let builder = builder.build()?;

    // setup termination handler
    let shutdown = CancellationToken::new();

    #[cfg(feature = "moq")]
    let moq_origin = zap_stream_core::hang::moq_lite::Origin::produce();

    let settings: Settings = builder.try_deserialize()?;

    let (overseer, api) = {
        #[allow(unused_mut)]
        let mut overseer = ZapStreamOverseer::from_settings(&settings, shutdown.clone()).await?;
        #[cfg(feature = "moq")]
        if let Some(ref ms) = settings.moq {
            overseer.set_moq_origin(moq_origin.clone(), ms.bind.clone());
        }

        let arc = Arc::new(overseer);
        let api = Api::new(arc.clone(), settings.clone());
        (arc, api)
    };
    // One-off reconciliation mode: recover expired invoices that actually settled
    if args.reconcile_payments {
        match &settings.overseer.payments {
            zap_stream::payments::PaymentBackend::NWC { url } => {
                PaymentHandler::reconcile_expired_nwc_payments(
                    url,
                    &overseer.database(),
                    &overseer.nostr_client(),
                )
                .await?;
            }
            zap_stream::payments::PaymentBackend::Gateway(_) => {
                error!(
                    "--reconcile-payments is not needed with the gateway backend, the poller reconciles"
                );
            }
            other => {
                error!(
                    "--reconcile-payments is only supported for the NWC backend (configured: {:?})",
                    other
                );
            }
        }
        return Ok(());
    }

    let mut tasks = vec![];

    //listen for invoice
    let backends = overseer.backends();
    if let Some(node) = backends.settle_node() {
        let handler = PaymentHandler::new(node, overseer.database(), overseer.nostr_client());
        tasks.push(handler.start_payment_handler(shutdown.clone()));
    }
    if let Some(gw) = backends.gateway.clone() {
        tasks.push(gw.start_poller(shutdown.clone()));
    }

    let shutdown_sig = shutdown.clone();
    ctrlc::set_handler(move || {
        info!("Shutdown requested!");
        shutdown_sig.cancel();
    })
    .expect("Error setting Ctrl-C handler");

    // HTTP server
    let http_addr: SocketAddr = settings.listen_http.parse()?;
    let admin_api_impl = ZapStreamAdminApiImpl::new(
        overseer.database(),
        PathBuf::from(&settings.output_dir),
        settings.endpoints.clone(),
        settings.endpoints_public_hostname.clone(),
        settings.admin_pubkey.clone(),
    )?;
    let mut server = Router::new()
        .merge(IndexRouter::new(overseer.stream_manager()))
        .merge(AxumApi::new(api.clone()))
        .merge(AxumAdminApi::new(admin_api_impl))
        .merge(WebSocketMetricsServer::new(
            overseer.database(),
            overseer.stream_manager(),
        ))
        .merge(ZapRouter::new(
            settings.public_url.clone(),
            overseer.nostr_client(),
            overseer.database(),
            api.clone(),
        ))
        .merge(MultiTrackRouter::new(MultiTrackEngine::new(
            MultiTrackEngineConfig {
                public_url: settings.public_url.clone(),
                dashboard_url: None,
            },
            overseer.clone(),
        )))
        .merge(ThumbServer::new(settings.output_dir.clone()));

    if let Some(gw) = backends.gateway.clone() {
        server = server.merge(zap_stream::http::GatewayRouter::router(gw));
    }

    #[cfg(feature = "hls")]
    {
        server = server.merge(zap_stream::http::HlsRouter::new(
            settings.output_dir.clone(),
            overseer.stream_manager(),
        ));
    }

    let shutdown_http = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        let listener = TcpListener::bind(&http_addr).await?;
        info!("Listening on: {}", http_addr);
        axum::serve(listener, server.layer(CorsLayer::very_permissive()))
            .with_graceful_shutdown(async move { shutdown_http.cancelled().await })
            .await?;
        info!("HTTP server shutdown.");
        Ok(())
    }));

    // QUIC server
    #[cfg(feature = "moq")]
    if let Some(cfg) = settings.moq {
        let mut server = cfg.init()?;
        tasks.push(tokio::spawn(async move {
            info!("MoQ server started..");

            while let Some(req) = server.accept().await {
                let session = match req
                    .with_publish(moq_origin.consume())
                    .with_consume(moq_origin.clone())
                    .accept()
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        error!("Failed to accept QUIC/WebTransport session {}", e);
                        continue;
                    }
                };
                tokio::spawn(async move {
                    if let Err(e) = session.closed().await {
                        error!("MoQ session closed with error {}", e);
                    }
                    info!("MoQ session closed.");
                });
            }
            Ok(())
        }));
    }

    // Background worker to check streams
    let bg = overseer.clone();
    let shutdown_bg = shutdown.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_bg.cancelled() => {
                    break;
                }
                v = bg.check_streams() => {
                    if let Err(e) = v {
                        error!("{}", e);
                    }
                }
            }
            sleep(Duration::from_secs(10)).await;
        }
        info!("Background processor shutdown.");
        Ok(())
    }));

    // create ingest endpoints
    for e in &settings.endpoints {
        match try_create_listener(
            e,
            &settings.output_dir,
            overseer.clone(),
            overseer.clone(),
            shutdown.clone(),
        ) {
            Ok(l) => tasks.push(l),
            Err(e) => error!("{}", e),
        }
    }

    // Join tasks and get errors
    for handle in tasks {
        match handle.await {
            Ok(Err(e)) => error!("{e}"),
            Err(e) => error!("{e}"),
            Ok(Ok(())) => info!("Task completed successfully."),
        }
    }
    info!("Server closed.");
    overseer.events().close().await;
    Ok(())
}
