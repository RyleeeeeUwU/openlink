//! USB networking (NCM): the headset's USB port as a network link to the PC, without developer
//! mode.
//!
//! Horizon OS lets an app ask for a direct network link to the computer on the other end of the
//! cable: a `ConnectivityManager.requestNetwork` for `TRANSPORT_USB` without the INTERNET and
//! TRUSTED capabilities. The system shows a consent dialog (only while the app is in the
//! foreground; an unanswered request is dropped after 30 s, so it is renewed), and once approved
//! the link comes up as a network of its own. It is IPv6 link-local only: no DHCP, no IPv4, no
//! route anywhere else. The PC's side is an ordinary network adapter (Windows 11's inbox UsbNcm
//! driver, Linux's `cdc_ncm`) with its own `fe80::` address.
//!
//! The request is a plain `ConnectivityManager.NetworkCallback` (a concrete class whose
//! callbacks do nothing), because a native app cannot subclass it; the network is found by
//! polling the networks the system has for one with the USB transport instead. Holding the
//! request also keeps the link up. Sockets reach it once the process is bound to the network
//! ([`bind_process`]); the server is found with `Hello` sent to the all-nodes multicast address
//! on its interface (see `openlink_client::discover`).

use android_activity::AndroidApp;
use jni::objects::{JObject, JObjectArray, JString, JValue};
use jni::refs::Global;
use jni::{jni_sig, jni_str};
use std::time::{Duration, Instant};

/// `NetworkCapabilities.TRANSPORT_USB` (API 31).
const TRANSPORT_USB: i32 = 8;
/// `NetworkCapabilities.NET_CAPABILITY_INTERNET`.
const NET_CAPABILITY_INTERNET: i32 = 12;
/// `NetworkCapabilities.NET_CAPABILITY_TRUSTED`.
const NET_CAPABILITY_TRUSTED: i32 = 14;
/// The system drops a request nobody answered after 30 s; ask again after that.
const RENEW: Duration = Duration::from_secs(35);

/// The approved USB link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// `Network.getNetworkHandle()`, for the NDK multinetwork API.
    pub handle: u64,
    pub interface: String,
    /// The interface's index: the scope of its link-local addresses.
    pub scope_id: u32,
}

/// Keeps a request for the USB network open.
pub struct UsbNetwork {
    app: AndroidApp,
    callback: Option<Global<JObject<'static>>>,
    requested: Option<Instant>,
    /// The last reason the link could not be used, logged once rather than every poll.
    last_problem: Option<String>,
}

impl UsbNetwork {
    pub fn new(app: AndroidApp) -> Self {
        Self { app, callback: None, requested: None, last_problem: None }
    }

    /// The link, once approved and up. Requests it (again) when needed, which shows the consent
    /// dialog the first time a PC is plugged in.
    pub fn poll(&mut self) -> Option<Link> {
        let problem = match find(&self.app) {
            Ok(Ok(link)) => {
                self.last_problem = None;
                return Some(link);
            }
            Ok(Err(skipped)) => skipped,
            Err(e) => Some(format!("cannot list networks: {e}")),
        };
        if problem != self.last_problem {
            if let Some(p) = &problem {
                log::warn!("USB network: {p}");
            }
            self.last_problem = problem;
        }
        if self.requested.is_none_or(|t| t.elapsed() >= RENEW) {
            self.requested = Some(Instant::now());
            match request(&self.app, self.callback.take()) {
                Ok(cb) => {
                    log::info!("USB network: requested (Horizon OS asks once for consent while a PC is connected)");
                    self.callback = Some(cb);
                }
                Err(e) => log::warn!("USB network: cannot request it: {e} (needs Horizon OS with USB networking)"),
            }
        }
        None
    }
}

/// Clears a pending Java exception, so the next JNI call works.
fn clear_exception(env: &jni::Env) {
    if env.exception_check() {
        env.exception_clear();
    }
}

fn connectivity_manager<'l>(env: &mut jni::Env<'l>, activity: &JObject) -> jni::errors::Result<JObject<'l>> {
    let name = env.new_string("connectivity")?; // Context.CONNECTIVITY_SERVICE
    env.call_method(
        activity,
        jni_str!("getSystemService"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
        &[JValue::Object(&name)],
    )?
    .l()
}

/// Requests the USB network, replacing `previous`'s request.
fn request(app: &AndroidApp, previous: Option<Global<JObject<'static>>>) -> jni::errors::Result<Global<JObject<'static>>> {
    crate::audio::with_activity(app, |env, activity| {
        env.with_local_frame(16, |env| {
            let cm = connectivity_manager(env, activity)?;
            let builder = env.new_object(jni_str!("android/net/NetworkRequest$Builder"), jni_sig!("()V"), &[])?;
            let b = env
                .call_method(
                    &builder,
                    jni_str!("addTransportType"),
                    jni_sig!("(I)Landroid/net/NetworkRequest$Builder;"),
                    &[JValue::Int(TRANSPORT_USB)],
                )?
                .l()?;
            for cap in [NET_CAPABILITY_INTERNET, NET_CAPABILITY_TRUSTED] {
                env.call_method(
                    &b,
                    jni_str!("removeCapability"),
                    jni_sig!("(I)Landroid/net/NetworkRequest$Builder;"),
                    &[JValue::Int(cap)],
                )?;
            }
            let req = env.call_method(&b, jni_str!("build"), jni_sig!("()Landroid/net/NetworkRequest;"), &[])?.l()?;
            let cb = env.new_object(jni_str!("android/net/ConnectivityManager$NetworkCallback"), jni_sig!("()V"), &[])?;
            let r = env.call_method(
                &cm,
                jni_str!("requestNetwork"),
                jni_sig!("(Landroid/net/NetworkRequest;Landroid/net/ConnectivityManager$NetworkCallback;)V"),
                &[JValue::Object(&req), JValue::Object(&cb)],
            );
            if let Err(e) = r {
                clear_exception(env);
                return Err(e);
            }
            // Only now drop the previous request: for a moment without any, the system tears
            // the link down and Horizon OS switches the USB port's functions back, which also
            // drops ADB; renewing every 35 s that way kept the link from ever settling.
            if let Some(prev) = previous {
                // Already unregistered if the system dropped it (IllegalArgumentException).
                let r = env.call_method(
                    &cm,
                    jni_str!("unregisterNetworkCallback"),
                    jni_sig!("(Landroid/net/ConnectivityManager$NetworkCallback;)V"),
                    &[JValue::Object(prev.as_ref())],
                );
                if r.is_err() {
                    clear_exception(env);
                }
            }
            env.new_global_ref(&cb)
        })
    })
}

/// The USB network, if the system has one up for us; else why a USB network it has cannot be
/// used (`None`: there is none).
fn find(app: &AndroidApp) -> jni::errors::Result<Result<Link, Option<String>>> {
    crate::audio::with_activity(app, |env, activity| {
        env.with_local_frame(32, |env| {
            let cm = connectivity_manager(env, activity)?;
            let all = env.call_method(&cm, jni_str!("getAllNetworks"), jni_sig!("()[Landroid/net/Network;"), &[])?.l()?;
            let all = env.cast_local::<JObjectArray<JObject>>(all)?;
            let mut skipped = None;
            for i in 0..all.len(env)? {
                let network = all.get_element(env, i)?;
                let caps = env
                    .call_method(
                        &cm,
                        jni_str!("getNetworkCapabilities"),
                        jni_sig!("(Landroid/net/Network;)Landroid/net/NetworkCapabilities;"),
                        &[JValue::Object(&network)],
                    )?
                    .l()?;
                if caps.is_null() {
                    continue;
                }
                let usb = env
                    .call_method(&caps, jni_str!("hasTransport"), jni_sig!("(I)Z"), &[JValue::Int(TRANSPORT_USB)])?
                    .z()?;
                if !usb {
                    continue;
                }
                let handle = env.call_method(&network, jni_str!("getNetworkHandle"), jni_sig!("()J"), &[])?.j()? as u64;
                let props = env
                    .call_method(
                        &cm,
                        jni_str!("getLinkProperties"),
                        jni_sig!("(Landroid/net/Network;)Landroid/net/LinkProperties;"),
                        &[JValue::Object(&network)],
                    )?
                    .l()?;
                if props.is_null() {
                    skipped = Some("a USB network is up, but it has no link properties".to_string());
                    continue;
                }
                let name = env.call_method(&props, jni_str!("getInterfaceName"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
                if name.is_null() {
                    skipped = Some("a USB network is up, but it has no interface".to_string());
                    continue;
                }
                let name = env.cast_local::<JString>(name)?;
                let interface = name.try_to_string(env)?;
                let Ok(c_name) = std::ffi::CString::new(interface.clone()) else { continue };
                // SAFETY: a valid C string.
                let scope_id = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
                if scope_id == 0 {
                    // The interface is going away, or this process cannot see it.
                    skipped = Some(format!("USB network interface {interface} has no index here"));
                    continue;
                }
                return Ok(Ok(Link { handle, interface, scope_id }));
            }
            Ok(Err(skipped))
        })
    })
}

/// Makes the USB link the process's network, so the sockets opened after this reach it. Nothing
/// else in the app needs another network once the PC is on the cable.
pub fn bind_process(link: &Link) -> std::io::Result<()> {
    // SAFETY: plain call with a handle the system gave us.
    if unsafe { ndk_sys::android_setprocnetwork(link.handle) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Undoes [`bind_process`]: sockets use the default network (Wi-Fi) again.
pub fn unbind_process() {
    // SAFETY: plain call; 0 is NETWORK_UNSPECIFIED.
    unsafe { ndk_sys::android_setprocnetwork(0) };
}
