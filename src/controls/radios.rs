//! Windows radio (Wi-Fi / Bluetooth) control (worker thread).

use std::sync::mpsc::{self, Receiver, Sender};

use ada_core::worker;
use windows::Devices::Radios::{
    Radio, RadioKind as WinRadioKind, RadioState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioKind {
    Wifi,
    Bluetooth,
}

enum Cmd {
    Refresh,
    Set { kind: RadioKind, on: bool },
}

enum Reply {
    Snapshot { wifi: Option<bool>, bluetooth: Option<bool> },
    SetDone { wifi: Option<bool>, bluetooth: Option<bool> },
}

pub struct Radios {
    cmd_tx: Sender<Cmd>,
    reply_rx: Receiver<Reply>,
    wifi: Option<bool>,
    bluetooth: Option<bool>,
    airplane_on: bool,
    airplane_prev: Option<Vec<(RadioKind, bool)>>,
    pending_count: usize,
}

impl Radios {
    pub fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let (reply_tx, reply_rx) = mpsc::channel::<Reply>();

        worker::spawn("radios", move || {
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    Cmd::Refresh => {
                        let (w, b) = fetch_snapshot();
                        let _ = reply_tx.send(Reply::Snapshot {
                            wifi: w,
                            bluetooth: b,
                        });
                    }
                    Cmd::Set { kind, on } => {
                        let _ = set_radio(kind, on);
                        let (w, b) = fetch_snapshot();
                        let _ = reply_tx.send(Reply::SetDone {
                            wifi: w,
                            bluetooth: b,
                        });
                    }
                }
            }
        });

        let this = Self {
            cmd_tx,
            reply_rx,
            wifi: None,
            bluetooth: None,
            airplane_on: false,
            airplane_prev: None,
            pending_count: 0,
        };
        let _ = this.cmd_tx.send(Cmd::Refresh);
        this
    }

    pub fn refresh(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Refresh);
    }

    pub fn poll(&mut self) {
        while let Ok(reply) = self.reply_rx.try_recv() {
            match reply {
                Reply::Snapshot { wifi, bluetooth } => {
                    if wifi.is_some() {
                        self.wifi = wifi;
                    }
                    if bluetooth.is_some() {
                        self.bluetooth = bluetooth;
                    }
                }
                Reply::SetDone { wifi, bluetooth } => {
                    if wifi.is_some() {
                        self.wifi = wifi;
                    }
                    if bluetooth.is_some() {
                        self.bluetooth = bluetooth;
                    }
                    if self.pending_count > 0 {
                        self.pending_count -= 1;
                    }
                }
            }
        }
    }

    pub fn wifi(&self) -> Option<bool> {
        self.wifi
    }

    pub fn bluetooth(&self) -> Option<bool> {
        self.bluetooth
    }

    pub fn airplane_on(&self) -> bool {
        self.airplane_on
    }

    pub fn set(&mut self, kind: RadioKind, on: bool) {
        if self.cmd_tx.send(Cmd::Set { kind, on }).is_ok() {
            self.pending_count += 1;
        }
    }

    pub fn set_airplane(&mut self, on: bool) {
        if on == self.airplane_on {
            return;
        }
        if on {
            let mut prev = Vec::new();
            if let Some(v) = self.wifi {
                prev.push((RadioKind::Wifi, v));
            }
            if let Some(v) = self.bluetooth {
                prev.push((RadioKind::Bluetooth, v));
            }
            self.airplane_prev = Some(prev);
            self.airplane_on = true;
            self.set(RadioKind::Wifi, false);
            self.set(RadioKind::Bluetooth, false);
        } else {
            self.airplane_on = false;
            if let Some(prev) = self.airplane_prev.take() {
                for (kind, state) in prev {
                    self.set(kind, state);
                }
            } else {
                self.set(RadioKind::Wifi, true);
                self.set(RadioKind::Bluetooth, true);
            }
        }
    }
}

fn fetch_snapshot() -> (Option<bool>, Option<bool>) {
    let _ = Radio::RequestAccessAsync().and_then(|op| op.get());

    let op = match Radio::GetRadiosAsync() {
        Ok(o) => o,
        Err(_) => return (None, None),
    };
    let radios = match op.get() {
        Ok(r) => r,
        Err(_) => return (None, None),
    };

    let mut wifi = None;
    let mut bluetooth = None;
    let size = radios.Size().unwrap_or(0);
    for i in 0..size {
        if let Ok(radio) = radios.GetAt(i) {
            if let (Ok(kind), Ok(state)) = (radio.Kind(), radio.State()) {
                let on = state == RadioState::On;
                if kind == WinRadioKind::WiFi {
                    wifi = Some(on);
                } else if kind == WinRadioKind::Bluetooth {
                    bluetooth = Some(on);
                }
            }
        }
    }
    (wifi, bluetooth)
}

fn set_radio(kind: RadioKind, on: bool) -> bool {
    let _ = Radio::RequestAccessAsync().and_then(|op| op.get());

    let op = match Radio::GetRadiosAsync() {
        Ok(o) => o,
        Err(_) => return false,
    };
    let radios = match op.get() {
        Ok(r) => r,
        Err(_) => return false,
    };

    let target = match kind {
        RadioKind::Wifi => WinRadioKind::WiFi,
        RadioKind::Bluetooth => WinRadioKind::Bluetooth,
    };
    let desired = if on {
        RadioState::On
    } else {
        RadioState::Off
    };

    let size = radios.Size().unwrap_or(0);
    for i in 0..size {
        if let Ok(radio) = radios.GetAt(i) {
            if let Ok(k) = radio.Kind() {
                if k == target {
                    if let Ok(set_op) = radio.SetStateAsync(desired) {
                        if set_op.get().is_ok() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}