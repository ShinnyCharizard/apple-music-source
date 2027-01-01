//! Bounded concurrent JSON-RPC process plugin and isolated `--fairplay-worker` entry point.
//!
//! Stdout belongs exclusively to the JSON-RPC host protocol (or internal worker protocol
//! when invoked with `--fairplay-worker`).

#![forbid(unsafe_code)]

use apple_music_plugin::companion::CompanionConfig;
use apple_music_plugin::fault::RpcFault;
use apple_music_plugin::host_relay::HostRelay;
use apple_music_plugin::service::Service;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

const WORKERS: usize = 8;
const IN_FLIGHT: usize = 32;
const MAX_LINE: usize = 4 * 1024 * 1024;

struct Slots {
    used: Mutex<usize>,
    freed: Condvar,
}

impl Slots {
    fn acquire(&self) {
        let mut used = self.used.lock().unwrap();
        while *used >= IN_FLIGHT {
            used = self.freed.wait(used).unwrap();
        }
        *used += 1;
    }

    fn release(&self) {
        *self.used.lock().unwrap() -= 1;
        self.freed.notify_one();
    }
}

#[derive(PartialEq, Eq)]
struct Directories {
    data: PathBuf,
    cache: PathBuf,
}

fn parse_directories(params: &Value) -> Result<Directories, String> {
    let resolve = |key: &str, env_var: &str| {
        let named = match params.get(key) {
            None | Some(Value::Null) => std::env::var_os(env_var).map(PathBuf::from),
            Some(found) => found.as_str().map(PathBuf::from),
        };
        named
            .filter(|path| path.is_absolute())
            .ok_or_else(|| {
                format!("initialize requires an absolute {key} (or absolute {env_var})")
            })
    };
    Ok(Directories {
        data: resolve("data_dir", "PLUGIN_DATA_DIR")?,
        cache: resolve("cache_dir", "PLUGIN_CACHE_DIR")?,
    })
}

fn reply_error(output: &Mutex<std::io::Stdout>, message: &Value, fault: &RpcFault) {
    if let Some(id) = message.get("id") {
        let mut error = json!({"code": fault.code, "message": fault.message});
        if let Some(ref data) = fault.data {
            error["data"] = data.clone();
        }
        let line = json!({"jsonrpc": "2.0", "id": id, "error": error});
        let mut stdout = output.lock().unwrap();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

fn initialize(
    started: &OnceLock<(Directories, Service)>,
    host_relay: &Arc<HostRelay>,
    output: &Mutex<std::io::Stdout>,
    message: &Value,
) {
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let opened = parse_directories(&params).and_then(|dirs| {
        if let Some((current, service)) = started.get() {
            return if *current == dirs {
                Ok(service)
            } else {
                Err("plugin directories cannot change during a run".into())
            };
        }
        let companion = CompanionConfig::from_initialize(&params);
        let service = Service::with_companion(&dirs.data, &dirs.cache, host_relay.clone(), companion)?;
        Ok(&started.get_or_init(|| (dirs, service)).1)
    });
    match opened {
        Ok(service) => call(service, output, message),
        Err(reason) => {
            eprintln!("Apple Music plugin failed to initialize: {reason}");
            reply_error(
                output,
                message,
                &RpcFault::invalid(format!("The plugin could not start: {reason}")),
            );
        }
    }
}

fn dispatch(
    started: &OnceLock<(Directories, Service)>,
    output: &Mutex<std::io::Stdout>,
    message: &Value,
) {
    match started.get() {
        Some((_, service)) => call(service, output, message),
        None => reply_error(output, message, &RpcFault::uninitialized()),
    }
}

fn call(service: &Service, output: &Mutex<std::io::Stdout>, message: &Value) {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = match message.get("params") {
        Some(Value::Null) | None => json!({}),
        Some(params) => params.clone(),
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service.handle(method, &params)
    }));
    match outcome {
        Ok(Ok(result)) => {
            if let Some(id) = message.get("id") {
                let line = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let mut stdout = output.lock().unwrap();
                let _ = writeln!(stdout, "{line}");
                let _ = stdout.flush();
            }
        }
        Ok(Err(fault)) => reply_error(output, message, &fault),
        Err(_) => reply_error(
            output,
            message,
            &RpcFault::new(
                -32000,
                "The plugin could not complete this request. Refresh and try again.",
            ),
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if args.get(1).map(String::as_str) == Some("--fairplay-worker") {
        apple_music_plugin::fairplay::worker::run(&args);
    }
    if args.iter().skip(1).any(|a| a == "--managed") {
        apple_music_plugin::companion::run_managed(&args);
    }

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let started = Arc::new(OnceLock::<(Directories, Service)>::new());
    let output = Arc::new(Mutex::new(std::io::stdout()));
    let host_relay = HostRelay::new();
    {
        let out_for_relay = output.clone();
        host_relay.attach(Arc::new(move |line: Value| {
            let mut stdout = out_for_relay.lock().unwrap_or_else(|e| e.into_inner());
            writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())
        }));
    }
    let slots = Arc::new(Slots {
        used: Mutex::new(0),
        freed: Condvar::new(),
    });
    let (sender, receiver) = mpsc::channel::<Value>();
    let receiver = Arc::new(Mutex::new(receiver));

    let workers: Vec<_> = (0..WORKERS)
        .map(|index| {
            let (started, output, slots, receiver) = (
                started.clone(),
                output.clone(),
                slots.clone(),
                receiver.clone(),
            );
            std::thread::Builder::new()
                .name(format!("rpc-{index}"))
                .spawn(move || loop {
                    let next = receiver.lock().unwrap().recv();
                    let Ok(message) = next else { return };
                    dispatch(&started, &output, &message);
                    slots.release();
                })
                .expect("rpc worker threads start")
        })
        .collect();

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.len() > MAX_LINE {
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if !message.is_object() {
            continue;
        }
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("host.reply") {
            let params = message.get("params").unwrap_or(&Value::Null);
            host_relay.reply(params);
            continue;
        }
        if method == Some("initialize") {
            initialize(&started, &host_relay, &output, &message);
            continue;
        }
        slots.acquire();
        if method == Some("playback.event") {
            dispatch(&started, &output, &message);
            slots.release();
        } else if sender.send(message).is_err() {
            slots.release();
            break;
        }
    }

    host_relay.detach();
    drop(sender);
    for worker in workers {
        let _ = worker.join();
    }
    if let Some((_, service)) = started.get() {
        service.close();
    }
}
