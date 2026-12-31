//! Single-login Apple Account setup wizard, manual FairPlay fallbacks, 2FA flow,
//! and audio preferences — modeled on the host's Tidal 0.3.2 step-by-step wizard.
//!
//! The host shows roughly six lines of status/content text without scrolling, so
//! each step states one clear instruction, a notice replaces the step text on
//! errors, and `revision` only advances when the rendered page actually changes.
//!
//! Step 1 (Prepare): Download & SHA-256 verify Apple's 22 FairPlay libraries,
//!         with two explicit fallbacks (copyable Linux/Flatpak/Windows terminal
//!         commands + native folder picker import).
//! Step 2 (Sign in): Single Apple Account + password (+ 6-digit 2FA when asked).
//! Step 3 (Quality): Choose stereo quality (Hi-Res ALAC / Lossless ALAC / AAC)
//!         and Dolby Atmos (E-AC-3) preference.
//! Step 4 (Ready): Connected summary, quick quality/Atmos controls, pointer to
//!         the host's Plugin integration tab, check connection, sign out, forget.

use crate::fairplay::installer::{FairPlayInstaller, PlatformSupport};
use crate::fairplay::runtime::FairPlayRuntime;
use crate::fairplay::supervisor::{FairPlaySupervisor, WorkerPhase};
use crate::fault::RpcFault;
use crate::i18n::{is_spanish, tr};
use am_api::ApiClient;
use am_fairplay::{DrmAuthStep, LosslessStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use url::Url;
use zeroize::Zeroizing;

pub const QUALITIES: [(&str, &str, &str); 3] = [
    (
        "hires",
        "Hi-Res Lossless · ALAC (up to 24-bit/192 kHz)",
        "Hi-Res Lossless · ALAC (hasta 24-bit/192 kHz)",
    ),
    (
        "lossless",
        "Lossless · ALAC (up to 24-bit/48 kHz)",
        "Lossless · ALAC (hasta 24-bit/48 kHz)",
    ),
    ("aac", "AAC 256 kbps", "AAC 256 kbps"),
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Preferences {
    pub quality: String,
    pub prefer_atmos: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            quality: "hires".into(),
            prefer_atmos: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum AuthPhase {
    #[default]
    Idle,
    Submitting,
    NeedsCode,
    CodeRetry {
        expired: bool,
    },
    VerifyingApi,
    Connected {
        storefront: String,
    },
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Notice {
    text: String,
    failed: bool,
}

struct WizardState {
    revision: u64,
    phase: AuthPhase,
    busy: bool,
    manual_mode: bool,
    manual_windows: bool,
    choosing_quality: bool,
    notice: Option<Notice>,
    shown: Value,
}

/// Coordinates FairPlay installation, manual fallbacks, single-account auth, and preferences.
pub struct AccountManager {
    data_dir: PathBuf,
    runtime: Arc<FairPlayRuntime>,
    api: Arc<ApiClient>,
    prefs: Mutex<Preferences>,
    wizard: Arc<Mutex<WizardState>>,
}

impl AccountManager {
    pub fn new(
        data_dir: PathBuf,
        installer: Arc<FairPlayInstaller>,
        supervisor: Arc<FairPlaySupervisor>,
        api: Arc<ApiClient>,
    ) -> Self {
        let runtime = FairPlayRuntime::local(data_dir.clone(), installer, supervisor, None);
        Self::with_runtime(data_dir, runtime, api)
    }

    pub fn with_runtime(
        data_dir: PathBuf,
        runtime: Arc<FairPlayRuntime>,
        api: Arc<ApiClient>,
    ) -> Self {
        let prefs = load_preferences(&data_dir.join("preferences.json"));
        Self {
            data_dir,
            runtime,
            api,
            prefs: Mutex::new(prefs),
            wizard: Arc::new(Mutex::new(WizardState {
                revision: 1,
                phase: AuthPhase::Idle,
                busy: false,
                manual_mode: false,
                manual_windows: cfg!(target_os = "windows"),
                choosing_quality: false,
                notice: None,
                shown: Value::Null,
            })),
        }
    }

    pub fn preferences(&self) -> Preferences {
        self.prefs.lock().unwrap().clone()
    }

    /// Attempts to restore an existing FairPlay session into the API client,
    /// refreshing `MUSIC_TOKEN` automatically if Apple rejects the cached one.
    pub fn try_sync_session(&self) -> bool {
        if !self.runtime.is_ready() {
            return false;
        }
        let Ok(acct) = self.runtime.get_account() else {
            return false;
        };
        if acct.media_user_token.is_empty() {
            return false;
        }
        self.api.set_media_user_token(&acct.media_user_token);
        let sf = match self.api.verify_storefront() {
            Ok(code) => code,
            Err(am_api::ApiError::AuthRejected(_)) => {
                if let Ok(fresh) = self.runtime.refresh_tokens()
                    && !fresh.media_user_token.is_empty()
                {
                    self.api.set_media_user_token(&fresh.media_user_token);
                    self.api
                        .verify_storefront()
                        .unwrap_or_else(|_| self.api.storefront())
                } else {
                    self.api.storefront()
                }
            }
            Err(_) => self.api.storefront(),
        };
        let mut wz = self.wizard.lock().unwrap();
        if !wz.busy {
            wz.phase = AuthPhase::Connected { storefront: sf };
        }
        true
    }

    /// Actively verifies (and if expired, renews) the Apple Music session against
    /// `GET /v1/me/storefront`. Never reports success if Apple rejects authorization.
    fn verify_live_session(&self) -> Result<String, String> {
        if !self.runtime.is_ready() {
            return Err("FairPlay components are not installed.".into());
        }
        let acct = self.runtime.get_account()?;
        if acct.media_user_token.is_empty() {
            return Err("Not signed in to Apple Music.".into());
        }
        self.api.set_media_user_token(&acct.media_user_token);
        match self.api.verify_storefront() {
            Ok(sf) => {
                let mut wz = self.wizard.lock().unwrap();
                if !wz.busy {
                    wz.phase = AuthPhase::Connected {
                        storefront: sf.clone(),
                    };
                }
                Ok(sf)
            }
            Err(_) => {
                let fresh = self.runtime.refresh_tokens()?;
                if fresh.media_user_token.is_empty() {
                    return Err("Apple Music session expired; please sign in again.".into());
                }
                self.api.set_media_user_token(&fresh.media_user_token);
                let sf = self
                    .api
                    .verify_storefront()
                    .map_err(|e| e.to_string())?;
                let mut wz = self.wizard.lock().unwrap();
                if !wz.busy {
                    wz.phase = AuthPhase::Connected {
                        storefront: sf.clone(),
                    };
                }
                Ok(sf)
            }
        }
    }

    pub fn auth_status(&self) -> Value {
        let env = self.runtime.state();
        if !env.ready {
            return json!({
                "signed_in": false,
                "fairplay_ready": false,
                "setup_complete": false,
                "phase": "setup"
            });
        }
        let wz_phase = self.wizard.lock().unwrap().phase.clone();
        if matches!(wz_phase, AuthPhase::Submitting | AuthPhase::VerifyingApi) {
            return json!({
                "signed_in": false,
                "fairplay_ready": false,
                "setup_complete": false,
                "phase": "pending"
            });
        }
        if matches!(
            wz_phase,
            AuthPhase::NeedsCode | AuthPhase::CodeRetry { .. }
        ) {
            return json!({
                "signed_in": false,
                "fairplay_ready": false,
                "setup_complete": false,
                "challenge": true,
                "phase": "challenge"
            });
        }
        let worker_status = if matches!(env.worker_snapshot.phase, WorkerPhase::Idle)
            && !env.has_saved_session
        {
            Ok(LosslessStatus {
                available: true,
                active: false,
                restoring: false,
                detail: "Not signed in".into(),
            })
        } else {
            self.runtime.query_worker_status()
        };
        let active = worker_status.as_ref().is_ok_and(|s| s.active);
        let restoring = worker_status.as_ref().is_ok_and(|s| s.restoring);
        if active && !self.api.has_user_token() {
            let _ = self.try_sync_session();
        }
        let storefront = self.api.storefront();
        let phase = if active {
            "ready"
        } else if restoring {
            "pending"
        } else {
            "idle"
        };
        json!({
            "signed_in": active,
            "fairplay_ready": active,
            "setup_complete": active,
            "storefront": if storefront.is_empty() { Value::Null } else { json!(storefront) },
            "phase": phase
        })
    }

    /// Renders the settings wizard. Revision advances only when the page content
    /// changes so the host's periodic polling never invalidates an in-flight click.
    pub fn settings_document(&self, locale: &str, transient_notice: Option<String>) -> Value {
        let notice = transient_notice.map(|text| Notice { text, failed: false });
        self.render_with_notice(locale, notice, false)
    }

    fn render_with_notice(
        &self,
        locale: &str,
        override_notice: Option<Notice>,
        force_bump: bool,
    ) -> Value {
        let es = is_spanish(locale);
        let env = self.runtime.state();
        let support = env.platform;
        let components_ready = env.ready;
        let install_snap = env.install_progress;
        let worker_snap = env.worker_snapshot;
        let pause_secs = env.pause_remaining_secs;
        let worker_status = if components_ready {
            if matches!(worker_snap.phase, WorkerPhase::Idle) && !env.has_saved_session {
                Some(LosslessStatus {
                    available: true,
                    active: false,
                    restoring: false,
                    detail: "Not signed in".into(),
                })
            } else {
                self.runtime.query_worker_status().ok()
            }
        } else {
            None
        };
        if worker_status.as_ref().is_some_and(|s| s.active) && !self.api.has_user_token() {
            let _ = self.try_sync_session();
        }

        let (auth_phase, busy, manual_mode, manual_windows, choosing_quality, stored_notice) = {
            let mut wz = self.wizard.lock().unwrap();
            if components_ready {
                wz.manual_mode = false;
            }
            (
                wz.phase.clone(),
                wz.busy,
                wz.manual_mode,
                wz.manual_windows,
                wz.choosing_quality,
                wz.notice.clone(),
            )
        };

        let signed_in = worker_status.as_ref().is_some_and(|s| s.active)
            || matches!(auth_phase, AuthPhase::Connected { .. });
        let restoring = worker_status.as_ref().is_some_and(|s| s.restoring);

        let step: usize = if !components_ready {
            1
        } else if !signed_in {
            2
        } else if choosing_quality {
            3
        } else {
            4
        };

        let mut fields = Vec::new();
        let mut actions = Vec::new();
        let mut values = json!({});
        let mut waiting = false;
        let mut active_notice = override_notice.or(stored_notice);
        let mut step_text = String::new();
        let identity: &str;
        let title: &str;
        let phase_str: &str;
        let mut progress_obj = json!({"done": step.saturating_sub(1), "total": 4});

        if step == 1 {
            match support {
                PlatformSupport::Unsupported { reason } => {
                    identity = "components";
                    title = tr(locale, "Environment not supported", "Entorno no compatible");
                    phase_str = "failed";
                    active_notice = Some(Notice {
                        text: reason,
                        failed: true,
                    });
                    actions.push(action_btn(
                        "refresh",
                        tr(locale, "Check environment again", "Comprobar entorno de nuevo"),
                        &[],
                        false,
                    ));
                }
                PlatformSupport::LinuxNative | PlatformSupport::WindowsWsl2 { .. } => {
                    if manual_mode && !install_snap.running {
                        identity = "manual";
                        title = tr(
                            locale,
                            "Manual FairPlay download",
                            "Descarga manual de FairPlay",
                        );
                        phase_str = if active_notice.as_ref().is_some_and(|n| n.failed) {
                            "failed"
                        } else {
                            "pending"
                        };
                        step_text = tr(
                            locale,
                            "Option A: run the command below to download the 22 .so files into Downloads/apple-music-fairplay.\nOption B: pick that folder (or any folder with the 22 .so files) below and press Import selected folder.",
                            "Opción A: ejecuta el comando para descargar los 22 archivos .so en Downloads/apple-music-fairplay.\nOpción B: selecciona esa carpeta (o cualquier carpeta con los 22 .so) abajo y pulsa Importar carpeta seleccionada.",
                        )
                        .to_owned();

                        let cmd_text = if manual_windows {
                            self.runtime.manual_windows_command()
                        } else {
                            self.runtime.manual_linux_command()
                        };
                        let cmd_label = if manual_windows {
                            tr(
                                locale,
                                "Option A · Windows PowerShell command",
                                "Opción A · Comando de PowerShell (Windows)",
                            )
                        } else {
                            tr(
                                locale,
                                "Option A · Linux terminal command",
                                "Opción A · Comando de terminal (Linux)",
                            )
                        };
                        fields.push(copy_field("manual_command", cmd_label));
                        values["manual_command"] = json!(cmd_text);
                        fields.push(path_field(
                            "manual_dir",
                            tr(
                                locale,
                                "Option B · Folder containing the 22 FairPlay .so files",
                                "Opción B · Carpeta con los 22 archivos .so de FairPlay",
                            ),
                        ));
                        actions.push(action_btn(
                            "check_components",
                            tr(
                                locale,
                                "Verify downloaded files",
                                "Verificar archivos descargados",
                            ),
                            &[],
                            false,
                        ));
                        actions.push(action_btn(
                            "import_components",
                            tr(
                                locale,
                                "Import selected folder",
                                "Importar carpeta seleccionada",
                            ),
                            &["manual_dir"],
                            false,
                        ));
                        actions.push(action_btn(
                            "toggle_manual_os",
                            if manual_windows {
                                tr(locale, "Show Linux command", "Ver comando de Linux")
                            } else {
                                tr(locale, "Show Windows command", "Ver comando de Windows")
                            },
                            &[],
                            false,
                        ));
                        actions.push(action_btn(
                            "back_to_auto",
                            tr(
                                locale,
                                "Back to automatic download",
                                "Volver a descarga automática",
                            ),
                            &[],
                            false,
                        ));
                    } else {
                        identity = "components";
                        title = tr(
                            locale,
                            "Prepare Apple Music playback",
                            "Prepara la reproducción de Apple Music",
                        );
                        progress_obj = json!({
                            "done": install_snap.done_bytes,
                            "total": install_snap.total_bytes
                        });
                        if install_snap.running {
                            phase_str = "running";
                            waiting = true;
                            if install_snap.done_bytes == 0 {
                                progress_obj = json!({});
                            }
                            let done_mb = install_snap.done_bytes as f64 / (1024.0 * 1024.0);
                            let total_mb =
                                (install_snap.total_bytes.max(1) as f64) / (1024.0 * 1024.0);
                            step_text = if es {
                                format!(
                                    "Descargando y verificando bibliotecas FairPlay ({done_mb:.1} / {total_mb:.1} MiB).\n{}",
                                    install_snap.current_file
                                )
                            } else {
                                format!(
                                    "Downloading and verifying FairPlay libraries ({done_mb:.1} / {total_mb:.1} MiB).\n{}",
                                    install_snap.current_file
                                )
                            };
                            actions.push(action_btn(
                                "cancel_components",
                                tr(locale, "Cancel download", "Cancelar descarga"),
                                &[],
                                false,
                            ));
                        } else if let Some(err) = install_snap.error {
                            phase_str = "failed";
                            if active_notice.is_none() {
                                active_notice = Some(Notice {
                                    text: if es {
                                        format!("La descarga automática falló: {err}\nReintenta o usa Descarga manual (comandos o carpeta local).")
                                    } else {
                                        format!("Automatic download failed: {err}\nRetry below or use Manual download (commands or local folder).")
                                    },
                                    failed: true,
                                });
                            }
                            actions.push(action_btn(
                                "install_components",
                                tr(locale, "Retry download", "Reintentar descarga"),
                                &[],
                                false,
                            ));
                            actions.push(action_btn(
                                "manual_setup",
                                tr(
                                    locale,
                                    "Manual download (commands & folder)",
                                    "Descarga manual (comandos y carpeta)",
                                ),
                                &[],
                                false,
                            ));
                        } else {
                            phase_str = if active_notice.as_ref().is_some_and(|n| n.failed) {
                                "failed"
                            } else {
                                "pending"
                            };
                            let env_line = match support {
                                PlatformSupport::WindowsWsl2 { ref distro } => {
                                    if es {
                                        format!("WSL2 listo ({distro}, x86_64). ")
                                    } else {
                                        format!("WSL2 ready ({distro}, x86_64). ")
                                    }
                                }
                                _ => String::new(),
                            };
                            step_text = if es {
                                format!(
                                    "{env_line}1. Pulsa Descargar componentes FairPlay (~65 MiB, 22 archivos de Apple).\n2. Cada archivo se verifica por tamaño exacto y SHA-256; nunca se incluyen en el plugin.\n3. Si tu red bloquea la descarga, elige Descarga manual."
                                )
                            } else {
                                format!(
                                    "{env_line}1. Press Download FairPlay components (~65 MiB, 22 Apple files).\n2. Every file is verified by exact size and SHA-256; never bundled with this plugin.\n3. If your network blocks the download, choose Manual download."
                                )
                            };
                            actions.push(action_btn(
                                "install_components",
                                tr(
                                    locale,
                                    "Download FairPlay components",
                                    "Descargar componentes FairPlay",
                                ),
                                &[],
                                false,
                            ));
                            actions.push(action_btn(
                                "manual_setup",
                                tr(
                                    locale,
                                    "Manual download (commands & folder)",
                                    "Descarga manual (comandos y carpeta)",
                                ),
                                &[],
                                false,
                            ));
                        }
                    }
                }
            }
        } else if step == 2 {
            if let WorkerPhase::Failed(ref err) = worker_snap.phase {
                identity = "account";
                title = tr(locale, "FairPlay runtime stopped", "El runtime de FairPlay se detuvo");
                phase_str = "failed";
                active_notice = Some(Notice {
                    text: err.clone(),
                    failed: true,
                });
                actions.push(action_btn(
                    "retry_runtime",
                    tr(locale, "Retry runtime", "Reintentar runtime"),
                    &[],
                    false,
                ));
            } else if busy
                || restoring
                || matches!(auth_phase, AuthPhase::Submitting | AuthPhase::VerifyingApi)
            {
                identity = "account";
                title = tr(locale, "Signing in to Apple Music", "Iniciando sesión en Apple Music");
                phase_str = "running";
                waiting = true;
                // Leave `progress` empty while waiting so The host renders its
                // native indeterminate sweeping bar (`StatusArea.sweeping`).
                progress_obj = json!({});
                step_text = match auth_phase {
                    AuthPhase::VerifyingApi => tr(
                        locale,
                        "FairPlay connected. Verifying your Apple Music region…",
                        "FairPlay conectado. Verificando la región de tu cuenta…",
                    )
                    .to_owned(),
                    _ => tr(
                        locale,
                        "Connecting to Apple Account. A verification code field will appear if Apple asks for one.",
                        "Conectando con Apple Account. Aparecerá un campo de código si Apple solicita verificación.",
                    )
                    .to_owned(),
                };
                actions.push(action_btn(
                    "cancel_sign_in",
                    tr(locale, "Cancel", "Cancelar"),
                    &[],
                    false,
                ));
            } else if matches!(
                auth_phase,
                AuthPhase::NeedsCode | AuthPhase::CodeRetry { .. }
            ) {
                identity = "code";
                title = tr(locale, "Enter verification code", "Ingresa el código de verificación");
                phase_str = if matches!(auth_phase, AuthPhase::CodeRetry { .. }) {
                    "failed"
                } else {
                    "pending"
                };
                step_text = match auth_phase {
                    AuthPhase::CodeRetry { expired: true } => tr(
                        locale,
                        "The verification code expired. Request a new code or enter the latest six digits.",
                        "El código expiró. Solicita uno nuevo o ingresa los seis dígitos más recientes.",
                    )
                    .to_owned(),
                    AuthPhase::CodeRetry { expired: false } => tr(
                        locale,
                        "That code did not work. Check the six digits on your Apple device and try again.",
                        "Ese código no funcionó. Revisa los seis dígitos en tu dispositivo Apple e intenta de nuevo.",
                    )
                    .to_owned(),
                    _ => tr(
                        locale,
                        "Enter the six-digit verification code sent to your Apple devices.",
                        "Ingresa el código de seis dígitos enviado a tus dispositivos Apple.",
                    )
                    .to_owned(),
                };
                fields.push(text_field(
                    "code",
                    tr(locale, "Six-digit code", "Código de 6 dígitos"),
                    false,
                    16,
                ));
                actions.push(action_btn(
                    "submit_code",
                    tr(locale, "Verify code", "Verificar código"),
                    &["code"],
                    false,
                ));
                actions.push(action_btn(
                    "resend_code",
                    tr(locale, "Send new code", "Enviar código nuevo"),
                    &[],
                    false,
                ));
                actions.push(action_btn(
                    "cancel_sign_in",
                    tr(locale, "Cancel", "Cancelar"),
                    &[],
                    false,
                ));
            } else {
                identity = "account";
                title = tr(locale, "Sign in to Apple Music", "Inicia sesión en Apple Music");
                let paused = self.sign_in_pause_remaining(&auth_phase, pause_secs);
                let is_paused = paused.is_some();
                phase_str = if matches!(auth_phase, AuthPhase::Failed(_))
                    || is_paused
                    || active_notice.as_ref().is_some_and(|n| n.failed)
                {
                    "failed"
                } else {
                    "pending"
                };
                if let AuthPhase::Failed(ref msg) = auth_phase
                    && active_notice.is_none()
                {
                    active_notice = Some(Notice {
                        text: msg.clone(),
                        failed: true,
                    });
                } else if let Some(left_secs) = paused
                    && active_notice.is_none()
                {
                    let wait = if left_secs < 90 {
                        if es {
                            format!("{left_secs} segundos")
                        } else {
                            format!("{left_secs} seconds")
                        }
                    } else {
                        let mins = (left_secs + 30) / 60;
                        if es {
                            format!("{mins} minutos")
                        } else {
                            format!("{mins} minutes")
                        }
                    };
                    active_notice = Some(Notice {
                        text: if es {
                            format!("Pausa local de protección ({wait}) por intentos fallidos previos. Si ya cambiaste tu contraseña, marca la casilla abajo e inicia sesión de nuevo.")
                        } else {
                            format!("Local safety pause ({wait}) after previous failed attempts. If you already changed your password, check the box below and sign in again.")
                        },
                        failed: true,
                    });
                }
                step_text = tr(
                    locale,
                    "Sign in once with your Apple Account. The same session powers your library, ALAC Hi-Res and Dolby Atmos.\nYour password stays in memory only during sign-in and is never saved to disk.",
                    "Inicia sesión una sola vez con tu Apple Account. La misma sesión habilita biblioteca, ALAC Hi-Res y Dolby Atmos.\nTu contraseña solo vive en memoria durante el acceso y nunca se guarda en disco.",
                )
                .to_owned();
                fields.push(text_field("email", "Apple Account", false, 320));
                fields.push(text_field(
                    "password",
                    tr(locale, "Password", "Contraseña"),
                    true,
                    512,
                ));
                if is_paused {
                    fields.push(toggle_field(
                        "reset_pause",
                        tr(
                            locale,
                            "I already changed my password, try again",
                            "Ya cambié mi contraseña, probar de nuevo",
                        ),
                    ));
                    values["reset_pause"] = json!(false);
                    actions.push(action_btn(
                        "sign_in",
                        tr(locale, "Sign in", "Iniciar sesión"),
                        &["email", "password", "reset_pause"],
                        false,
                    ));
                } else {
                    actions.push(action_btn(
                        "sign_in",
                        tr(locale, "Sign in", "Iniciar sesión"),
                        &["email", "password"],
                        false,
                    ));
                }
            }
        } else if step == 3 {
            identity = "quality";
            title = tr(
                locale,
                "Choose playback quality",
                "Elige la calidad de reproducción",
            );
            phase_str = "ready";
            let prefs = self.preferences();
            step_text = tr(
                locale,
                "Apple Music is connected. Pick your maximum stereo quality and whether to prefer Dolby Atmos (E-AC-3) when available.\nWhen a track has no Atmos mix, playback falls back to the stereo quality selected below.",
                "Apple Music está conectado. Elige tu calidad estéreo máxima y si prefieres Dolby Atmos (E-AC-3) cuando esté disponible.\nCuando una pista no tiene mezcla Atmos, se reproduce con la calidad estéreo elegida abajo.",
            )
            .to_owned();
            fields.push(quality_select_field(locale));
            fields.push(toggle_field(
                "prefer_atmos",
                tr(
                    locale,
                    "Prefer Dolby Atmos (E-AC-3) when available (independent of stereo quality)",
                    "Preferir Dolby Atmos (E-AC-3) cuando esté disponible (independiente de la calidad estéreo)",
                ),
            ));
            values["quality"] = json!(prefs.quality);
            values["prefer_atmos"] = json!(prefs.prefer_atmos);
            actions.push(action_btn(
                "save_preferences",
                tr(locale, "Save and continue", "Guardar y continuar"),
                &["quality", "prefer_atmos"],
                false,
            ));
        } else {
            identity = "done";
            title = tr(
                locale,
                "Apple Music is connected",
                "Apple Music está conectado",
            );
            phase_str = "ready";
            progress_obj = json!({});
            let storefront = self.api.storefront();
            let sf_line = if storefront.is_empty() {
                tr(locale, "Connected to Apple Music.", "Conectado a Apple Music.").to_owned()
            } else if es {
                format!("Conectado a Apple Music (región: {}).", storefront.to_ascii_uppercase())
            } else {
                format!("Connected to Apple Music (region: {}).", storefront.to_ascii_uppercase())
            };
            step_text = format!(
                "{sf_line}\n{}\n{}",
                tr(
                    locale,
                    "Dolby Atmos (E-AC-3) is optional and independent: if off or unavailable for a track, your stereo quality below is used.",
                    "Dolby Atmos (E-AC-3) es opcional e independiente: si está desactivado o no existe para una pista, se usa tu calidad estéreo abajo."
                ),
                tr(
                    locale,
                    "Next: open the “Plugin integration” tab above to choose what Apple Music adds to your Albums, Tracks and Home.",
                    "Siguiente: abre la pestaña “Integración de plugins” arriba para elegir qué añade Apple Music a tus Álbumes, Pistas e Inicio."
                )
            );

            let prefs = self.preferences();
            fields.push(quality_select_field(locale));
            fields.push(toggle_field(
                "prefer_atmos",
                tr(
                    locale,
                    "Prefer Dolby Atmos (E-AC-3) when available (falls back to stereo quality above)",
                    "Preferir Dolby Atmos (E-AC-3) cuando esté disponible (usa la calidad estéreo de arriba como respaldo)",
                ),
            ));
            values["quality"] = json!(prefs.quality);
            values["prefer_atmos"] = json!(prefs.prefer_atmos);
            actions.push(action_btn(
                "save_preferences",
                tr(locale, "Save audio settings", "Guardar ajustes de audio"),
                &["quality", "prefer_atmos"],
                false,
            ));
            actions.push(action_btn(
                "verify_session",
                tr(locale, "Check connection", "Comprobar conexión"),
                &[],
                false,
            ));
            actions.push(action_btn(
                "sign_out",
                tr(locale, "Sign out", "Cerrar sesión"),
                &[],
                true,
            ));
            actions.push(action_btn(
                "forget_device",
                tr(locale, "Forget this device", "Olvidar este dispositivo"),
                &[],
                true,
            ));
        }

        let done_steps = if identity == "done" { 4 } else { step - 1 };
        let step_defs = [
            ("components", tr(locale, "Prepare", "Preparar")),
            ("account", tr(locale, "Sign in", "Cuenta")),
            ("quality", tr(locale, "Quality", "Calidad")),
            ("ready", tr(locale, "Ready", "Listo")),
        ];
        let steps: Vec<Value> = step_defs
            .iter()
            .enumerate()
            .map(|(idx, (id, lbl))| {
                let state = if idx < done_steps {
                    "complete"
                } else if idx + 1 == step {
                    "current"
                } else {
                    "upcoming"
                };
                json!({"id": id, "label": lbl, "state": state})
            })
            .collect();

        let status_label = if identity == "done" {
            tr(locale, "Ready", "Listo").to_owned()
        } else if es {
            format!("Paso {step} de 4")
        } else {
            format!("Step {step} of 4")
        };

        // Tidal 0.3.2 visibility rule: a notice takes the place of the step's
        // text so errors are never pushed below the host's ~6-line viewport.
        let (content, notices) = match active_notice {
            Some(n) => (Vec::new(), vec![n.text]),
            None if !step_text.is_empty() => (vec![json!({"text": step_text})], Vec::new()),
            None => (Vec::new(), Vec::new()),
        };

        let page = json!({
            "wizard": {
                "step": step,
                "total": 4,
                "id": identity,
                "waiting": waiting,
                "refresh_ms": if waiting { 1500 } else { 0 },
                "steps": steps,
                "title": title,
                "eyebrow": "APPLE MUSIC (LOSSLESS)",
                "description": ""
            },
            "progress": progress_obj,
            "status": {
                "phase": phase_str,
                "label": status_label,
                "description": ""
            },
            "form": {
                "fields": fields,
                "actions": actions,
                "unsupported": []
            },
            "values": values,
            "links": [],
            "content": content,
            "notices": notices
        });

        let mut wz = self.wizard.lock().unwrap();
        if force_bump || wz.shown != page {
            if wz.shown != Value::Null {
                wz.revision += 1;
            }
            wz.shown = page.clone();
        }
        let mut answer = page;
        answer["revision"] = json!(wz.revision);
        answer
    }

    pub fn submit(self: &Arc<Self>, params: &Value, locale: &str) -> Result<Value, RpcFault> {
        let current_rev = self.wizard.lock().unwrap().revision;
        if params.get("revision").and_then(Value::as_u64) != Some(current_rev) {
            return Ok(self.render_with_notice(
                locale,
                Some(Notice {
                    text: tr(
                        locale,
                        "The settings view changed. Review the step and try again.",
                        "La pantalla cambió. Revisa el paso e intenta de nuevo.",
                    )
                    .to_owned(),
                    failed: true,
                }),
                true,
            ));
        }
        let action = params
            .get("action")
            .or_else(|| params.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let values = params
            .get("values")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        {
            let mut wz = self.wizard.lock().unwrap();
            wz.notice = None;
        }

        match action {
            "install_components" => {
                {
                    let mut wz = self.wizard.lock().unwrap();
                    wz.manual_mode = false;
                }
                self.runtime.start_install();
                Ok(self.render_with_notice(locale, None, true))
            }
            "cancel_components" => {
                self.runtime.cancel_install();
                Ok(self.render_with_notice(
                    locale,
                    Some(Notice {
                        text: tr(
                            locale,
                            "Download cancellation requested.",
                            "Cancelación de descarga solicitada.",
                        )
                        .to_owned(),
                        failed: false,
                    }),
                    true,
                ))
            }
            "manual_setup" => {
                {
                    let mut wz = self.wizard.lock().unwrap();
                    wz.manual_mode = true;
                }
                Ok(self.render_with_notice(locale, None, true))
            }
            "back_to_auto" => {
                {
                    let mut wz = self.wizard.lock().unwrap();
                    wz.manual_mode = false;
                }
                Ok(self.render_with_notice(locale, None, true))
            }
            "toggle_manual_os" => {
                {
                    let mut wz = self.wizard.lock().unwrap();
                    wz.manual_mode = true;
                    wz.manual_windows = !wz.manual_windows;
                }
                Ok(self.render_with_notice(locale, None, true))
            }
            "check_components" => match self.runtime.verify_existing_cache() {
                Ok(()) => {
                    self.wizard.lock().unwrap().manual_mode = false;
                    Ok(self.render_with_notice(locale, None, true))
                }
                Err(err) => Ok(self.render_with_notice(
                    locale,
                    Some(Notice {
                        text: err,
                        failed: true,
                    }),
                    true,
                )),
            },
            "import_components" => {
                let raw_path = values
                    .get("manual_dir")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let Some(dir) = parse_local_dir_input(raw_path) else {
                    return Ok(self.render_with_notice(
                        locale,
                        Some(Notice {
                            text: tr(
                                locale,
                                "Choose a local folder containing the 22 FairPlay .so files first.",
                                "Selecciona primero una carpeta local que contenga los 22 archivos .so de FairPlay.",
                            )
                            .to_owned(),
                            failed: true,
                        }),
                        true,
                    ));
                };
                match self.runtime.import_from_directory(&dir) {
                    Ok(()) => {
                        self.wizard.lock().unwrap().manual_mode = false;
                        Ok(self.render_with_notice(locale, None, true))
                    }
                    Err(err) => Ok(self.render_with_notice(
                        locale,
                        Some(Notice {
                            text: err,
                            failed: true,
                        }),
                        true,
                    )),
                }
            }
            "refresh" => {
                self.runtime.refresh_platform();
                Ok(self.render_with_notice(locale, None, false))
            }
            "retry_runtime" => {
                let notice = match self.runtime.retry_worker() {
                    Ok(()) => None,
                    Err(err) => Some(Notice {
                        text: err,
                        failed: true,
                    }),
                };
                Ok(self.render_with_notice(locale, notice, true))
            }
            "sign_in" => {
                let email = values
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let password = Zeroizing::new(
                    values
                        .get("password")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                );
                if email.is_empty()
                    || email.len() > 320
                    || password.is_empty()
                    || password.len() > 512
                {
                    return Err(RpcFault::invalid(tr(
                        locale,
                        "Enter your Apple Account and password.",
                        "Ingresa tu Apple Account y contraseña.",
                    )));
                }
                if values.get("reset_pause").and_then(Value::as_bool) == Some(true) {
                    self.runtime.clear_sign_in_pause();
                }
                self.start_auth_job(AuthJob::SignIn { email, password });
                Ok(self.render_with_notice(locale, None, true))
            }
            "submit_code" => {
                let raw = values.get("code").and_then(Value::as_str).unwrap_or("");
                let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
                if digits.len() != 6 {
                    return Err(RpcFault::invalid(tr(
                        locale,
                        "Enter the six-digit verification code.",
                        "Ingresa el código de verificación de seis dígitos.",
                    )));
                }
                self.start_auth_job(AuthJob::SubmitCode { code: digits });
                Ok(self.render_with_notice(locale, None, true))
            }
            "resend_code" => {
                self.start_auth_job(AuthJob::ResendCode);
                Ok(self.render_with_notice(locale, None, true))
            }
            "cancel_sign_in" => {
                let _ = self.runtime.cancel_sign_in();
                let mut wz = self.wizard.lock().unwrap();
                wz.busy = false;
                wz.phase = AuthPhase::Idle;
                drop(wz);
                Ok(self.render_with_notice(locale, None, true))
            }
            "verify_session" => {
                let notice = match self.verify_live_session() {
                    Ok(sf) => Notice {
                        text: if is_spanish(locale) {
                            format!("Conexión verificada correctamente ({}).", sf.to_uppercase())
                        } else {
                            format!("Connection verified ({}).", sf.to_uppercase())
                        },
                        failed: false,
                    },
                    Err(err) => Notice {
                        text: if is_spanish(locale) {
                            format!("La sesión de Apple Music requiere volver a iniciar sesión: {err}")
                        } else {
                            format!("Apple Music session needs sign-in again: {err}")
                        },
                        failed: true,
                    },
                };
                Ok(self.render_with_notice(locale, Some(notice), true))
            }
            "save_preferences" => {
                let mut prefs = self.prefs.lock().unwrap();
                if let Some(q) = values.get("quality").and_then(Value::as_str) {
                    if !QUALITIES.iter().any(|(k, _, _)| *k == q) {
                        return Err(RpcFault::invalid("Unknown audio quality option."));
                    }
                    prefs.quality = q.to_owned();
                }
                if let Some(atmos) = values.get("prefer_atmos").and_then(Value::as_bool) {
                    prefs.prefer_atmos = atmos;
                }
                let _ = save_preferences(&self.data_dir.join("preferences.json"), &prefs);
                drop(prefs);
                let was_choosing = {
                    let mut wz = self.wizard.lock().unwrap();
                    let prev = wz.choosing_quality;
                    wz.choosing_quality = false;
                    prev
                };
                let notice = (!was_choosing).then(|| Notice {
                    text: tr(
                        locale,
                        "Audio settings saved.",
                        "Ajustes de audio guardados.",
                    )
                    .to_owned(),
                    failed: false,
                });
                Ok(self.render_with_notice(locale, notice, true))
            }
            "toggle_atmos" => {
                let mut prefs = self.prefs.lock().unwrap();
                prefs.prefer_atmos = !prefs.prefer_atmos;
                let _ = save_preferences(&self.data_dir.join("preferences.json"), &prefs);
                drop(prefs);
                Ok(self.render_with_notice(locale, None, true))
            }
            "sign_out" | "forget_device" => {
                let forget = action == "forget_device";
                self.logout(forget)?;
                Ok(self.render_with_notice(
                    locale,
                    Some(Notice {
                        text: tr(
                            locale,
                            "Signed out of Apple Music.",
                            "Sesión de Apple Music cerrada.",
                        )
                        .to_owned(),
                        failed: false,
                    }),
                    true,
                ))
            }
            other if other.starts_with("quality_") => {
                let chosen = &other["quality_".len()..];
                if !QUALITIES.iter().any(|(k, _, _)| *k == chosen) {
                    return Err(RpcFault::invalid("Unknown audio quality option."));
                }
                let mut prefs = self.prefs.lock().unwrap();
                prefs.quality = chosen.to_owned();
                let _ = save_preferences(&self.data_dir.join("preferences.json"), &prefs);
                drop(prefs);
                // Choosing a quality on Step 3 advances straight to Ready (Tidal 0.3.2 behavior).
                self.wizard.lock().unwrap().choosing_quality = false;
                Ok(self.render_with_notice(locale, None, true))
            }
            _ => Err(RpcFault::invalid("Unknown settings action.")),
        }
    }

    pub fn logout(&self, forget_device: bool) -> Result<(), RpcFault> {
        self.api.clear_session();
        let res = self.runtime.sign_out(forget_device);
        let mut wz = self.wizard.lock().unwrap();
        wz.busy = false;
        wz.phase = AuthPhase::Idle;
        wz.choosing_quality = false;
        wz.revision += 1;
        wz.shown = Value::Null;
        res.map_err(|e| RpcFault::new(-32000, e))
    }

    pub fn close(&self) {
        self.runtime.close();
    }

    fn sign_in_pause_remaining(
        &self,
        auth_phase: &AuthPhase,
        env_pause_secs: Option<u64>,
    ) -> Option<u64> {
        if let Some(secs) = env_pause_secs {
            return Some(secs);
        }
        if let AuthPhase::Failed(msg) = auth_phase {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("retry after")
                || lower.contains("safety pause")
                || lower.contains("paused for")
                || lower.contains("locked")
                || lower.contains("bloquead")
            {
                return Some(60);
            }
        }
        None
    }

    fn start_auth_job(self: &Arc<Self>, job: AuthJob) {
        {
            let mut wz = self.wizard.lock().unwrap();
            if wz.busy {
                return;
            }
            wz.busy = true;
            wz.phase = AuthPhase::Submitting;
            wz.notice = None;
        }
        let this = self.clone();
        let _ = thread::Builder::new()
            .name("am-auth-job".into())
            .spawn(move || {
                let step = match job {
                    AuthJob::SignIn { email, password } => {
                        this.runtime.sign_in(&email, &password)
                    }
                    AuthJob::SubmitCode { code } => this.runtime.submit_code(&code),
                    AuthJob::ResendCode => this.runtime.resend_code(),
                };
                match step {
                    Ok(DrmAuthStep::Done) => {
                        {
                            let mut wz = this.wizard.lock().unwrap();
                            wz.phase = AuthPhase::VerifyingApi;
                        }
                        let mut sf = String::new();
                        if let Ok(acct) = this.runtime.get_account()
                            && !acct.media_user_token.is_empty()
                        {
                            this.api.set_media_user_token(&acct.media_user_token);
                            if let Ok(code) = this.api.verify_storefront() {
                                sf = code;
                            }
                        }
                        let mut wz = this.wizard.lock().unwrap();
                        wz.busy = false;
                        wz.phase = AuthPhase::Connected { storefront: sf };
                        wz.choosing_quality = true;
                    }
                    Ok(DrmAuthStep::NeedsCode) => {
                        let mut wz = this.wizard.lock().unwrap();
                        wz.busy = false;
                        wz.phase = AuthPhase::NeedsCode;
                    }
                    Ok(DrmAuthStep::CodeRetry { expired }) => {
                        let mut wz = this.wizard.lock().unwrap();
                        wz.busy = false;
                        wz.phase = AuthPhase::CodeRetry { expired };
                    }
                    Ok(DrmAuthStep::Failed(msg)) | Err(msg) => {
                        let mut wz = this.wizard.lock().unwrap();
                        wz.busy = false;
                        wz.phase = AuthPhase::Failed(msg);
                    }
                }
            });
    }
}

enum AuthJob {
    SignIn {
        email: String,
        password: Zeroizing<String>,
    },
    SubmitCode {
        code: String,
    },
    ResendCode,
}

fn quality_select_field(locale: &str) -> Value {
    let es = is_spanish(locale);
    let choices: Vec<Value> = QUALITIES
        .iter()
        .map(|(key, en, es_lbl)| {
            json!({
                "label": if es { *es_lbl } else { *en },
                "value": *key
            })
        })
        .collect();
    json!({
        "key": "quality",
        "label": tr(
            locale,
            "Stereo playback quality",
            "Calidad de reproducción estéreo",
        ),
        "description": "",
        "required": true,
        "control": {
            "type": "select",
            "choices": choices
        }
    })
}

fn action_btn(key: &str, label: &str, fields: &[&str], destructive: bool) -> Value {
    let mut obj = json!({
        "key": key,
        "label": label,
        "fields": fields,
    });
    if destructive {
        obj["destructive"] = json!("account");
    }
    obj
}

fn text_field(key: &str, label: &str, secret: bool, max_length: usize) -> Value {
    json!({
        "key": key,
        "label": label,
        "description": "",
        "required": true,
        "control": {
            "type": if secret { "secret" } else { "text" },
            "max_length": max_length
        }
    })
}

fn copy_field(key: &str, label: &str) -> Value {
    json!({
        "key": key,
        "label": label,
        "description": "",
        "required": false,
        "control": {
            "type": "copy"
        }
    })
}

fn path_field(key: &str, label: &str) -> Value {
    json!({
        "key": key,
        "label": label,
        "description": "",
        "required": true,
        "control": {
            "type": "path",
            "directory": true
        }
    })
}

fn toggle_field(key: &str, label: &str) -> Value {
    json!({
        "key": key,
        "label": label,
        "description": "",
        "required": false,
        "control": {
            "type": "toggle"
        }
    })
}

fn parse_local_dir_input(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("file://") {
        Url::parse(raw).ok()?.to_file_path().ok()
    } else {
        let p = PathBuf::from(raw);
        p.is_absolute().then_some(p)
    }
}

fn load_preferences(path: &Path) -> Preferences {
    let Ok(bytes) = fs::read(path) else {
        return Preferences::default();
    };
    let Ok(mut prefs) = serde_json::from_slice::<Preferences>(&bytes) else {
        return Preferences::default();
    };
    if !QUALITIES.iter().any(|(k, _, _)| *k == prefs.quality) {
        prefs.quality = "hires".into();
    }
    prefs
}

fn save_preferences(path: &Path, prefs: &Preferences) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(prefs)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}
