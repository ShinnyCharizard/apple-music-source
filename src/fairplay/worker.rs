//! Isolated Linux `--fairplay-worker` subprocess entry point.
//!
//! Runs `am_fairplay::Account` in its own process so libhybris and Apple's
//! Android `.so` libraries never enter the main plugin's address space.
//! Speaks versioned JSON-lines on stdin/stdout; logs only to stderr (secrets redacted).

use crate::fairplay::protocol::{WorkerCommand, WorkerEvent, WorkerRequest, PROTOCOL_VERSION};
use base64::Engine;
use am_fairplay::{Account, FairPlay, Paths, SampleDecryptor};
use am_stream::asset::{DecryptorFactory, ReqwestRangeFetcher, StreamAsset, StreamManager};
use am_stream::hls;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

struct WorkerStderrLogger;

static WORKER_LOGGER: WorkerStderrLogger = WorkerStderrLogger;

impl log::Log for WorkerStderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

fn init_worker_logger() {
    let _ = log::set_logger(&WORKER_LOGGER);
    log::set_max_level(log::LevelFilter::Info);
}

struct FairPlayDecryptorFactory {
    fairplay: Arc<FairPlay>,
}

impl DecryptorFactory for FairPlayDecryptorFactory {
    fn create(&self) -> Box<dyn SampleDecryptor + Send> {
        Box::new(self.fairplay.decryptor())
    }
}

fn emit(event: &WorkerEvent) {
    let mut out = io::stdout().lock();
    if serde_json::to_writer(&mut out, event).is_ok() {
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn emit_error(id: Option<u64>, code: &str, message: impl Into<String>) {
    emit(&WorkerEvent::Error {
        id,
        code: code.to_owned(),
        message: message.into(),
    });
}

fn parse_arg(args: &[String], flag: &str) -> Result<PathBuf, String> {
    let pos = args
        .iter()
        .position(|a| a == flag)
        .ok_or_else(|| format!("missing required worker argument {flag}"))?;
    let val = args
        .get(pos + 1)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing value for {flag}"))?;
    let path = PathBuf::from(val);
    if !path.is_absolute() {
        return Err(format!("{flag} must be an absolute path"));
    }
    Ok(path)
}

/// Runs the FairPlay worker loop until `Shutdown` or stdin EOF, then exits via `_exit`.
pub fn run(args: &[String]) -> ! {
    init_worker_logger();

    let paths = match (
        parse_arg(args, "--library"),
        parse_arg(args, "--linker-dir"),
        parse_arg(args, "--lib64-dir"),
        parse_arg(args, "--session-dir"),
    ) {
        (Ok(library), Ok(linker_dir), Ok(lib64_dir), Ok(base_dir)) => {
            Paths::new(library, linker_dir, lib64_dir, base_dir)
        }
        (a, b, c, d) => {
            let msg = [a.err(), b.err(), c.err(), d.err()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; ");
            eprintln!("fairplay-worker setup error: {msg}");
            am_fairplay::exit(2);
        }
    };

    let account: Arc<Account> = Account::new(paths);
    account.restore();
    let http = match am_stream::http_client() {
        Ok(c) => c,
        Err(err) => {
            eprintln!("fairplay-worker http client error: {err}");
            am_fairplay::exit(2);
        }
    };
    let fetcher = Arc::new(ReqwestRangeFetcher::new(http.clone()));
    let streams = Arc::new(StreamManager::new());

    emit(&WorkerEvent::Ready {
        protocol_version: PROTOCOL_VERSION,
        backend: "libhybris".into(),
    });

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: WorkerRequest = match serde_json::from_str(&line) {
            Ok(req) => req,
            Err(err) => {
                emit_error(None, "bad_request", format!("invalid JSON: {err}"));
                continue;
            }
        };
        let id = Some(req.id);
        match req.cmd {
            WorkerCommand::Hello { protocol_version } => {
                if protocol_version != PROTOCOL_VERSION {
                    emit_error(id, "protocol_mismatch", "protocol version mismatch");
                    continue;
                }
                emit(&WorkerEvent::Ack { id });
            }
            WorkerCommand::Ping => emit(&WorkerEvent::Pong { id }),
            WorkerCommand::Status => {
                let s = account.status();
                emit(&WorkerEvent::Status {
                    id,
                    available: s.available,
                    active: s.active,
                    restoring: s.restoring,
                    detail: s.detail,
                });
            }
            WorkerCommand::Restore => {
                account.restore();
                emit(&WorkerEvent::Ack { id });
            }
            WorkerCommand::SignIn { apple_id, password } => {
                let step = account.sign_in(&apple_id, &password);
                emit(&WorkerEvent::from_auth_step(id, step));
            }
            WorkerCommand::SubmitCode { code } => {
                let step = account.submit_code(&code);
                emit(&WorkerEvent::from_auth_step(id, step));
            }
            WorkerCommand::ResendCode => {
                let step = account.resend_code();
                emit(&WorkerEvent::from_auth_step(id, step));
            }
            WorkerCommand::CancelSignIn => {
                account.cancel_sign_in();
                emit(&WorkerEvent::Ack { id });
            }
            WorkerCommand::ClearSignInPause => {
                account.clear_sign_in_pause();
                emit(&WorkerEvent::Ack { id });
            }
            WorkerCommand::SignOut { scope } => {
                streams.close_all();
                let res = if scope == "device" {
                    account.forget_device()
                } else {
                    account.sign_out()
                };
                match res {
                    Ok(()) => emit(&WorkerEvent::Ack { id }),
                    Err(err) => emit_error(id, "sign_out_failed", err.to_string()),
                }
            }
            WorkerCommand::GetAccount => match account.account() {
                Ok(info) => emit(&WorkerEvent::Account {
                    id,
                    media_user_token: info.media_user_token,
                    storefront_id: info.storefront_id,
                }),
                Err(err) => emit_error(id, "unauthorized", err.to_string()),
            },
            WorkerCommand::RefreshTokens => match account.refresh_tokens() {
                Ok(info) => emit(&WorkerEvent::Account {
                    id,
                    media_user_token: info.media_user_token,
                    storefront_id: info.storefront_id,
                }),
                Err(err) => emit_error(id, "unauthorized", err.to_string()),
            },
            WorkerCommand::ResolveHls { adam_id } => {
                match account.fairplay().and_then(|fp| fp.hls_url(&adam_id)) {
                    Some(url) => emit(&WorkerEvent::Hls { id, url }),
                    None => emit_error(id, "unavailable", "no HLS URL from FairPlay session"),
                }
            }
            WorkerCommand::StreamOpen {
                track_id,
                enhanced_hls,
                quality,
                prefer_atmos,
            } => {
                let Some(fp) = account.fairplay() else {
                    emit_error(id, "unauthorized", "FairPlay session is not active");
                    continue;
                };
                log::info!("stream_open_begin track={track_id}");
                let hls_from_fp = fp.hls_url(&track_id);
                let hls_source = if hls_from_fp.is_some() {
                    "fairplay"
                } else {
                    "catalog"
                };
                let master_url = hls_from_fp.or(enhanced_hls);
                let Some(master_url) = master_url else {
                    log::warn!("stream_open track={track_id}: no HLS master playlist available");
                    emit_error(id, "unavailable", "no HLS master playlist available");
                    continue;
                };
                let opened = (|| -> Result<(u64, am_stream::asset::StreamInfo), String> {
                    let master = hls::fetch_master(&http, &master_url).map_err(|e| e.to_string())?;
                    let (codec, variant_url) =
                        StreamAsset::select_variant(&master, &quality, prefer_atmos)
                            .map_err(|e| e.to_string())?;
                    let media = hls::fetch_media(&http, &variant_url).map_err(|e| e.to_string())?;
                    log::info!(
                        "stream_open track={track_id} source={hls_source} codec={} segments={} keys={}",
                        codec.as_str(),
                        media.ranges.len(),
                        media.keys().len()
                    );
                    let decryptors = Arc::new(FairPlayDecryptorFactory {
                        fairplay: fp.clone(),
                    });
                    let asset = StreamAsset::open(
                        track_id.clone(),
                        codec,
                        media,
                        fetcher.clone(),
                        decryptors,
                        streams.budget(),
                    )
                    .map_err(|e| e.to_string())?;
                    let info = asset.info().clone();
                    let sid = streams.insert(asset);
                    Ok((sid, info))
                })();
                match opened {
                    Ok((stream_id, info)) => emit(&WorkerEvent::StreamOpened {
                        id,
                        stream_id,
                        codec: info.codec.as_str().to_owned(),
                        content_type: info.content_type.to_owned(),
                        sample_rate: info.sample_rate,
                        channels: info.channels,
                        bit_depth: info.bit_depth,
                        duration_ms: info.duration_ms,
                        content_length: info.content_length,
                    }),
                    Err(msg) => {
                        log::warn!("stream_open_failed track={track_id} source={hls_source}: {msg}");
                        emit_error(id, "stream_open_failed", msg);
                    }
                }
            }
            WorkerCommand::StreamRead {
                stream_id,
                offset,
                len,
            } => {
                let capped = len.min(512 * 1024);
                let Some(asset) = streams.get(stream_id) else {
                    emit_error(id, "not_found", "stream not found");
                    continue;
                };
                match asset.read_range(offset, capped) {
                    Ok(bytes) => emit(&WorkerEvent::StreamData {
                        id,
                        data_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    }),
                    Err(err) => emit_error(id, "stream_read_failed", err.to_string()),
                }
            }
            WorkerCommand::StreamClose { stream_id } => {
                streams.close(stream_id);
                emit(&WorkerEvent::Ack { id });
            }
            WorkerCommand::Shutdown => {
                streams.close_all();
                emit(&WorkerEvent::Ack { id });
                // Apple's Android C++ static destructors block normal exit after FairPlay loads.
                am_fairplay::exit(0);
            }
        }
    }

    am_fairplay::exit(0);
}
