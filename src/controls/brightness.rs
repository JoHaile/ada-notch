//! WMI brightness control (worker thread).
//!
//! Two quirks of the `WmiMonitorBrightness` providers:
//!
//! * Reading needs an explicit impersonation level on the WMI proxy, otherwise
//!   `Next` fails with `WBEM_E_ACCESS_DENIED`.
//! * `WmiSetBrightness` takes its arguments as 32-bit integers (`VT_I4`), not
//!   `VT_UI4`/`VT_UI1`, and the method signature has to be read from the class
//!   object rather than from an instance (instances from `ExecQuery` report
//!   `WBEM_E_INITIALIZATION_FAILURE`).

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, BSTR, GUID, VARIANT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoSetProxyBlanket, CLSCTX_INPROC_SERVER, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::System::Wmi::*;

pub enum Request {
    Get,
    Set(u8),
}

pub enum Reply {
    Level(Option<u8>),
}

pub struct Brightness {
    available: bool,
    current: Option<u8>,
    pending: Option<u8>,
    tx: Sender<Request>,
    rx: Receiver<Reply>,
    last_set: Instant,
}

const CLSID_WBEM_LOCATOR: GUID = GUID::from_u128(0x4590F811_1D3A_11D0_891F_00AA004B2E24);
const FLAGS_FORWARD: WBEM_GENERIC_FLAG_TYPE = WBEM_GENERIC_FLAG_TYPE(48);

fn connect() -> windows::core::Result<IWbemServices> {
    unsafe {
        let locator: IWbemLocator =
            CoCreateInstance(&CLSID_WBEM_LOCATOR, None, CLSCTX_INPROC_SERVER)?;
        let services: IWbemServices = locator.ConnectServer(
            &BSTR::from("ROOT\\WMI"),
            None::<&BSTR>,
            None::<&BSTR>,
            None::<&BSTR>,
            0,
            None::<&BSTR>,
            None::<&IWbemContext>,
        )?;
        // Without an impersonation level the local proxy is denied access when
        // the result set is actually fetched.
        let _ = CoSetProxyBlanket(
            &services,
            10, // RPC_C_AUTHN_WINNT
            0,  // RPC_C_AUTHZ_NONE
            None::<&windows::core::PCWSTR>,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        );
        Ok(services)
    }
}

fn read_brightness(services: &IWbemServices) -> Option<u8> {
    unsafe {
        let enumerator = services
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from("SELECT * FROM WmiMonitorBrightness"),
                FLAGS_FORWARD,
                None::<&IWbemContext>,
            )
            .ok()?;
        let mut objects = [None];
        let mut returned = 0u32;
        if enumerator
            .Next(WBEM_INFINITE, &mut objects, &mut returned)
            .is_err()
            || returned == 0
        {
            return None;
        }
        let obj = objects[0].as_ref()?;
        let mut var = VARIANT::new();
        obj.Get(w!("CurrentBrightness"), 0, &mut var, None, None)
            .ok()?;
        u32::try_from(&var).ok().map(|v| v.min(100) as u8)
    }
}

fn write_brightness(services: &IWbemServices, value: u8) -> bool {
    unsafe {
        let enumerator = match services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from("SELECT * FROM WmiMonitorBrightnessMethods"),
            WBEM_GENERIC_FLAG_TYPE(0),
            None::<&IWbemContext>,
        ) {
            Ok(e) => e,
            Err(_) => return false,
        };
        let mut objects = [None];
        let mut returned = 0u32;
        if enumerator
            .Next(WBEM_INFINITE, &mut objects, &mut returned)
            .is_err()
            || returned == 0
        {
            return false;
        }
        let obj = match objects[0].as_ref() {
            Some(o) => o,
            None => return false,
        };

        // The instance path identifies which monitor the method runs on.
        let mut path_var = VARIANT::new();
        if obj.Get(w!("__PATH"), 0, &mut path_var, None, None).is_err() {
            return false;
        }
        let path = match BSTR::try_from(&path_var) {
            Ok(p) => p,
            Err(_) => return false,
        };

        // The method signature lives on the class object.
        let mut class_obj: Option<IWbemClassObject> = None;
        if services
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None::<&IWbemContext>,
                Some(&mut class_obj),
                None,
            )
            .is_err()
        {
            return false;
        }
        let class_obj = match class_obj {
            Some(c) => c,
            None => return false,
        };

        let mut in_sig: Option<IWbemClassObject> = None;
        let mut out_sig: Option<IWbemClassObject> = None;
        if class_obj
            .GetMethod(w!("WmiSetBrightness"), 0, &mut in_sig, &mut out_sig)
            .is_err()
        {
            return false;
        }
        let in_sig = match in_sig {
            Some(s) => s,
            None => return false,
        };
        let in_params = match in_sig.SpawnInstance(0) {
            Ok(p) => p,
            Err(_) => return false,
        };

        let timeout = VARIANT::from(0i32);
        let brightness = VARIANT::from(i32::from(value.min(100)));
        if in_params.Put(w!("Timeout"), 0, &timeout, 0).is_err()
            || in_params
                .Put(w!("Brightness"), 0, &brightness, 0)
                .is_err()
        {
            return false;
        }

        services
            .ExecMethod(
                &path,
                &BSTR::from("WmiSetBrightness"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None::<&IWbemContext>,
                &in_params,
                None,
                None,
            )
            .is_ok()
    }
}

impl Brightness {
    pub fn new() -> Self {
        let (tx, requests) = mpsc::channel::<Request>();
        let (replies, rx) = mpsc::channel::<Reply>();
        thread::Builder::new()
            .name("wmi-brightness".to_string())
            .spawn(move || {
                unsafe {
                    let _ = RoInitialize(RO_INIT_MULTITHREADED);
                }
                let mut services: Option<IWbemServices> = None;
                while let Ok(request) = requests.recv() {
                    if services.is_none() {
                        services = connect().ok();
                    }
                    match request {
                        Request::Get => {
                            let level = services.as_ref().and_then(read_brightness);
                            let _ = replies.send(Reply::Level(level));
                        }
                        Request::Set(value) => {
                            let ok = services
                                .as_ref()
                                .is_some_and(|s| write_brightness(s, value));
                            if !ok {
                                // Reconnect on the next request: the proxy may
                                // have gone stale after a display change.
                                services = None;
                            }
                            let _ = replies.send(Reply::Level(if ok { Some(value) } else { None }));
                        }
                    }
                }
            })
            .ok();

        let mut this = Self {
            available: false,
            current: None,
            pending: None,
            tx,
            rx,
            last_set: Instant::now(),
        };
        this.refresh();
        this
    }

    pub fn refresh(&mut self) {
        let _ = self.tx.send(Request::Get);
    }

    pub fn poll(&mut self) {
        while let Ok(Reply::Level(level)) = self.rx.try_recv() {
            if let Some(v) = level {
                self.current = Some(v);
                self.available = true;
            }
        }
        if self.pending.is_some() && self.last_set.elapsed() >= Duration::from_millis(60) {
            self.flush();
        }
    }

    pub fn current(&self) -> Option<u8> {
        self.current
    }

    pub fn available(&self) -> bool {
        self.available
    }

    /// Updates the shown value immediately and pushes it to the display,
    /// throttled so dragging does not flood WMI.
    pub fn set(&mut self, value: u8) {
        let value = value.min(100);
        self.current = Some(value);
        self.pending = Some(value);
        if self.last_set.elapsed() >= Duration::from_millis(50) {
            self.flush();
        }
    }

    /// Sends the latest pending value (call on drag release).
    pub fn flush(&mut self) {
        if let Some(value) = self.pending.take() {
            if self.tx.send(Request::Set(value)).is_ok() {
                self.last_set = Instant::now();
            } else {
                self.pending = Some(value);
            }
        }
    }
}
