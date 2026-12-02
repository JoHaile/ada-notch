//! WASAPI audio mixer: master output volume, per-app sessions, mic mute.

use windows::core::PWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2, ISimpleAudioVolume,
    MMDeviceEnumerator, AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
    IMMDeviceEnumerator, eCapture, eConsole, eRender,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::core::Interface as _;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
};


#[derive(Clone)]
pub struct AudioSession {
    pub name: String,
    pub active: bool,
    pub system_sounds: bool,
    pub volume: f32,
    pub muted: bool,
}

pub struct AudioMixer {
    sessions: Vec<AudioSession>,
    session_volumes: Vec<ISimpleAudioVolume>,
    master_volume_handle: Option<IAudioEndpointVolume>,
    capture_volume_handle: Option<IAudioEndpointVolume>,
    mic_muted: bool,
}

impl AudioMixer {
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            session_volumes: Vec::new(),
            master_volume_handle: None,
            capture_volume_handle: None,
            mic_muted: false,
        }
    }

    pub fn refresh(&mut self) {
        self.sessions.clear();
        self.session_volumes.clear();
        self.master_volume_handle = None;

        unsafe {
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(_) => return,
                };

            // Master render endpoint
            if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
            {
                if let Ok(ep) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    self.master_volume_handle = Some(ep);
                }

                if let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) {
                    if let Ok(sess_enum) = manager.GetSessionEnumerator() {
                        let count = sess_enum.GetCount().unwrap_or(0);
                        let mut items: Vec<(AudioSession, ISimpleAudioVolume)> = Vec::new();
                        for i in 0..count {
                            let session: IAudioSessionControl = match sess_enum.GetSession(i) {
                                Ok(s) => s,
                                Err(_) => continue,
                            };
                            let control2: IAudioSessionControl2 = match session.cast::<IAudioSessionControl2>() {
                                Ok(c) => c,
                                Err(_) => continue,
                            };
                            let state = control2.GetState().unwrap_or(AudioSessionState(0));
                            if state == AudioSessionStateExpired {
                                continue;
                            }
                            let pid = control2.GetProcessId().unwrap_or(0);
                            let system_sounds = control2.IsSystemSoundsSession().0 == 0;
                            let vol: ISimpleAudioVolume = match session.cast::<ISimpleAudioVolume>() {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            let volume = vol.GetMasterVolume().unwrap_or(0.0);
                            let muted = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                            let active = state == AudioSessionStateActive;
                            let name = if system_sounds {
                                "System sounds".to_string()
                            } else {
                                process_name(pid)
                            };
                            items.push((
                                AudioSession {
                                    name,
                                    active,
                                    system_sounds,
                                    volume,
                                    muted,
                                },
                                vol,
                            ));
                        }
                        // sort: active first, system sounds last
                        items.sort_by(|a, b| {
                            let key = |x: &(AudioSession, ISimpleAudioVolume)| -> (u8, u8) {
                                (
                                    x.0.system_sounds as u8,
                                    if x.0.system_sounds {
                                        0
                                    } else if x.0.active {
                                        0
                                    } else {
                                        1
                                    },
                                )
                            };
                            key(a).cmp(&key(b))
                        });
                        for (s, v) in items {
                            self.sessions.push(s);
                            self.session_volumes.push(v);
                        }
                    }
                }
            }
        }
    }

    /// Re-reads the default capture endpoint's mute state. The endpoint handle
    /// is kept alive between calls so a transient activation failure does not
    /// make the mic tile jump back to "unmuted".
    pub fn refresh_mic(&mut self) {
        if self.capture_volume_handle.is_none() {
            unsafe {
                if let Ok(enumerator) =
                    CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                {
                    if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) {
                        if let Ok(ep) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                            self.capture_volume_handle = Some(ep);
                        }
                    }
                }
            }
        }
        if let Some(handle) = &self.capture_volume_handle {
            if let Ok(muted) = unsafe { handle.GetMute() } {
                self.mic_muted = muted.as_bool();
            }
        }
    }

    pub fn master_volume(&self) -> f32 {
        self.master_volume_handle
            .as_ref()
            .and_then(|h| unsafe { h.GetMasterVolumeLevelScalar().ok() })
            .unwrap_or(0.0)
    }

    pub fn master_muted(&self) -> bool {
        self.master_volume_handle
            .as_ref()
            .and_then(|h| unsafe { h.GetMute().ok() })
            .map(|b| b.as_bool())
            .unwrap_or(false)
    }

    pub fn set_master_volume(&mut self, v: f32) {
        if let Some(h) = &self.master_volume_handle {
            unsafe {
                let _ = h.SetMasterVolumeLevelScalar(v, std::ptr::null());
            }
        }
    }

    pub fn set_master_mute(&mut self, m: bool) {
        if let Some(h) = &self.master_volume_handle {
            unsafe {
                let _ = h.SetMute(m, std::ptr::null());
            }
        }
    }

    pub fn mic_muted(&self) -> bool {
        self.mic_muted
    }

    pub fn set_mic_mute(&mut self, m: bool) {
        if self.capture_volume_handle.is_none() {
            self.refresh_mic();
        }
        if let Some(h) = &self.capture_volume_handle {
            if unsafe { h.SetMute(m, std::ptr::null()) }.is_ok() {
                self.mic_muted = m;
            }
        }
    }

    pub fn sessions(&self) -> &[AudioSession] {
        &self.sessions
    }

    pub fn set_session_volume(&mut self, index: usize, v: f32) {
        if index < self.session_volumes.len() {
            let vol = &self.session_volumes[index];
            unsafe {
                let _ = vol.SetMasterVolume(v, std::ptr::null());
            }
            if index < self.sessions.len() {
                self.sessions[index].volume = v;
            }
        }
    }

    pub fn set_session_mute(&mut self, index: usize, m: bool) {
        if index < self.session_volumes.len() {
            let vol = &self.session_volumes[index];
            unsafe {
                let _ = vol.SetMute(m, std::ptr::null());
            }
            if index < self.sessions.len() {
                self.sessions[index].muted = m;
            }
        }
    }
}

fn process_name(pid: u32) -> String {
    if pid == 0 {
        return "Unknown".to_string();
    }
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => return format!("PID {}", pid),
        };
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        if res.is_err() {
            return format!("PID {}", pid);
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        let stem = std::path::Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        prettify(&stem)
    }
}

fn prettify(stem: &str) -> String {
    let key = stem.to_lowercase();
    let mapped = match key.as_str() {
        "chrome" => Some("Chrome"),
        "msedge" | "edge" => Some("Edge"),
        "firefox" => Some("Firefox"),
        "code" => Some("VS Code"),
        "devenv" => Some("Visual Studio"),
        "spotify" => Some("Spotify"),
        "discord" => Some("Discord"),
        "vlc" => Some("VLC"),
        "powershell" | "pwsh" => Some("PowerShell"),
        "windowsterminal" => Some("Terminal"),
        "brave" => Some("Brave"),
        "opera" => Some("Opera"),
        "telegram" => Some("Telegram"),
        "slack" => Some("Slack"),
        "zoom" => Some("Zoom"),
        "teams" | "ms-teams" => Some("Teams"),
        "steam" => Some("Steam"),
        "explorer" => Some("Explorer"),
        "javaw" | "java" => Some("Java"),
        _ => None,
    };
    if let Some(m) = mapped {
        return m.to_string();
    }
    let replaced = stem.replace('_', " ");
    let mut chars = replaced.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

