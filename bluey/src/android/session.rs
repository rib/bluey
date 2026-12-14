#![allow(unused)]

use core::fmt;
use std::collections::{HashMap, VecDeque};
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use dashmap::DashMap;
use function_name::named;
use futures::{stream::Fuse, StreamExt};
use jni::objects::{Global, JByteArray, JList, JObject, JString};
use jni::refs::LoaderContext;
use jni::sys::{jboolean, jint, jlong};
use jni::Env;
use log::{debug, error, info, trace, warn};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use uuid::Uuid;

use super::bindings::io::github::bluey_project::bluey::{
    BleDevice, BleSession, BleSessionAPI, BleSessionNativeInterface,
};
use super::{
    bindings, AndroidSessionHandle, GattCharacteristic, GattDescriptor, GattService, ScanResult,
};
use crate::characteristic::{CharacteristicProperties, WriteType};
use crate::session::{AndroidConfig, BackendSession, Filter, SessionConfig};
use crate::{try_u64_from_mac48_str, DescriptorHandle, GattError};
use crate::{Address, AndroidPermission, MAC};
use crate::{BackendEvent, CacheMode, CharacteristicHandle, PeripheralHandle, ServiceHandle};
use crate::{BackendPeripheralProperty, Error, Result};

// A Java callback can race with session teardown. Pass an opaque ID, so even
// a late callback can safely attempt to upgrade its session's weak reference.
static SESSIONS: LazyLock<DashMap<AndroidSessionHandle, Weak<AndroidSessionInner>>> =
    LazyLock::new(DashMap::new);
static NEXT_SESSION_ID: AtomicI64 = AtomicI64::new(1);

// Generated methods leave Java exceptions pending. Clear them before continuing
// the I/O loop or returning from a native callback, including on permission loss.
trait JniResultExt<T> {
    fn catch(self, env: &mut Env) -> Result<T>;
}

impl<T> JniResultExt<T> for jni::errors::Result<T> {
    fn catch(self, env: &mut Env) -> Result<T> {
        use jni::errors::Error::{CaughtJavaException, JavaException};

        let Err(JavaException) = self else {
            return Ok(self?);
        };
        let err = env.exception_catch().err().unwrap_or(JavaException);
        if let CaughtJavaException { exception, .. } = &err {
            if env.is_instance_of(exception, jni::jni_str!("java/lang/SecurityException"))? {
                return Err(Error::PeripheralAccessDenied);
            }
        }
        Err(err.into())
    }
}

fn optional_string(value: JString) -> Option<String> {
    (!value.is_null()).then(|| value.to_string())
}

impl From<jni::errors::Error> for Error {
    fn from(jerr: jni::errors::Error) -> Self {
        Error::Other(anyhow!(jerr))
    }
}

impl<T> From<tokio::sync::mpsc::error::SendError<T>> for Error {
    fn from(err: tokio::sync::mpsc::error::SendError<T>) -> Self {
        Error::Other(anyhow!("IO Error: {}", err))
    }
}

impl From<tokio::sync::oneshot::error::RecvError> for Error {
    fn from(err: tokio::sync::oneshot::error::RecvError) -> Self {
        Error::Other(anyhow!(err))
    }
}

impl From<uuid::Error> for Error {
    fn from(err: uuid::Error) -> Self {
        Error::Other(anyhow!(err))
    }
}

impl From<AndroidGattStatus> for Option<GattError> {
    fn from(status: AndroidGattStatus) -> Self {
        match status {
            AndroidGattStatus::Success => None,
            AndroidGattStatus::InsufAuthentication => Some(GattError::InsufficientAuthentication),
            AndroidGattStatus::InsufAuthorization => Some(GattError::InsufficientAuthorization),
            AndroidGattStatus::InsufEncryption => Some(GattError::InsufficientEncryption),
            AndroidGattStatus::WriteNotPermit => Some(GattError::WriteNotPermitted),
            AndroidGattStatus::ReadNotPermit => Some(GattError::ReadNotPermitted),
            AndroidGattStatus::Congested => Some(GattError::Congested),
            _ => Some(GattError::GeneralFailure(format!("{status:?}"))),
        }
    }
}

fn android_write_type(write_type: WriteType) -> jint {
    match write_type {
        WriteType::WithoutResponse => 1,
        WriteType::WithResponse => 2,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AndroidSession {
    inner: Arc<AndroidSessionInner>,
}

// Compile time assert that the AndroidSession is Send + Sync, considering we
// expect asynchronous callbacks from Java that may come from unknown threads
const _: () = {
    fn ensure_send_sync<T: Send + Sync>() {}
    fn assert() {
        ensure_send_sync::<AndroidSession>();
    }
};

impl Deref for AndroidSession {
    type Target = Arc<AndroidSessionInner>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Clone, Copy, Debug)]
enum AndroidBondState {
    None,    // 10 / 0xa
    Bonding, // 11 / 0xb
    Bonded,  // 12 // 0xc
}
impl From<i32> for AndroidBondState {
    fn from(val: i32) -> Self {
        match val {
            10 => AndroidBondState::None,
            11 => AndroidBondState::Bonding,
            12 => AndroidBondState::Bonded,
            _ => unreachable!(),
        }
    }
}

pub(crate) struct AndroidSessionInner {
    jvm: jni::JavaVM,
    // BleSession only holds a WeakReference to the Activity.
    _activity_ref: Global<JObject<'static>>,
    jsession: Global<BleSession<'static>>,
    session_id: AndroidSessionHandle,
    companion_enabled: bool,
    backend_bus: mpsc::UnboundedSender<BackendEvent>,
    peripheral_handles_by_mac: DashMap<u64, PeripheralHandle>,
    peripherals_by_handle: DashMap<PeripheralHandle, AndroidPeripheral>,
    next_peripheral_handle: AtomicU32,
}

impl Drop for AndroidSessionInner {
    fn drop(&mut self) {
        SESSIONS.remove(&self.session_id);
        if let Err(err) = self.jvm.attach_current_thread_for_scope(|env| {
            self.jsession
                .set_native_session_handle(env, AndroidSessionHandle::DETACHED)
                .catch(env)
        }) {
            error!("Failed to detach native handle from BleSession: {err}");
        }
    }
}

impl fmt::Debug for AndroidSessionInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidSessionInner")
            .field("session_id", &self.session_id)
            .finish()
    }
}

#[derive(Clone, Debug)]
struct AndroidPeripheral {
    inner: Arc<AndroidPeripheralInner>,
}
impl Deref for AndroidPeripheral {
    type Target = AndroidPeripheralInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug)]
enum IOCmd {
    RequestConnect {
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },

    ConnectionStatusNotify {
        connected: bool,
        status: jint,
    },
    BondingStateNotify {
        bond_state: AndroidBondState,
    },
    ReadRSSI {
        result_tx: tokio::sync::oneshot::Sender<Result<i16>>,
    },
    FinishReadRSSI {
        rssi: i16,
        status: AndroidGattStatus,
    },
    // Note: we sent a result after starting to discover services so we
    // can report any error with starting the request - we don't wait
    // until all the services are discovered (there will be a separate
    // event delivered for that)
    RequestDiscoverServices {
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    FinishDiscoverServices {
        status: AndroidGattStatus,
    },

    RequestReadCharacteristic {
        service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
        result_tx: tokio::sync::oneshot::Sender<Result<Vec<u8>>>,
    },
    FinishReadCharacteristic {
        characteristic_handle: CharacteristicHandle,
        status: AndroidGattStatus,
        value: Vec<u8>,
    },

    RequestWriteCharacteristic {
        service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
        value: Vec<u8>,
        write_type: crate::characteristic::WriteType,
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    FinishWriteCharacteristic {
        characteristic_handle: CharacteristicHandle,
        status: AndroidGattStatus,
    },

    RequestSubscribeCharacteristic {
        characteristic_handle: CharacteristicHandle,
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    RequestUnsubscribeCharacteristic {
        characteristic_handle: CharacteristicHandle,
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    CharacteristicNotify {
        service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
        value: Vec<u8>,
    },

    RequestReadDescriptor {
        service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
        descriptor_handle: DescriptorHandle,
        result_tx: tokio::sync::oneshot::Sender<Result<Vec<u8>>>,
    },
    FinishReadDescriptor {
        descriptor_handle: DescriptorHandle,
        status: AndroidGattStatus,
        value: Vec<u8>,
    },

    RequestWriteDescriptor {
        service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
        descriptor_handle: DescriptorHandle,
        value: Vec<u8>,
        //result_tx: tokio::sync::oneshot::Sender<Result<()>>,
    },
    FinishWriteDescriptor {
        descriptor_handle: DescriptorHandle,
        status: AndroidGattStatus,
    },
}

#[derive(Debug)]
struct AndroidPeripheralState {
    address: u64,

    // Only used when an application explicitly connects to the peripheral...
    ble_device: Option<Global<BleDevice<'static>>>,

    // A pending connect also needs cancelling, but once Android reports a
    // disconnect we can close the GATT client without waiting for another one.
    needs_disconnect: bool,

    // NB: we don't index services by uuid since it's possible for a device to
    // instantiate a service multiple times - each with the same uuid - but
    // with a different ATT handle.
    //
    // FIXME: switch this to a regular HashMap since we anyway have to lock
    // the peripheral inner to access
    gatt_services: DashMap<ServiceHandle, Global<GattService<'static>>>,

    // Similar to services, it's possible for a characteristic to be instantiated
    // multiple times per service by a device so we differentiate them by their
    // ATT handle.
    //
    // Note: the handles shouldn't be duplicated across services, so we don't
    // need to explicitly track the relationship between characteristics and
    // services here. (The frontend will be tracking the connection between
    // characteristics and services - we just need to be able to lookup the
    // BluetoothGattCharacteristic for a given handle in the future)
    gatt_characteristics: DashMap<CharacteristicHandle, Global<GattCharacteristic<'static>>>,

    gatt_descriptors: DashMap<DescriptorHandle, Global<GattDescriptor<'static>>>,

    // Note: these are a clone of the .io state, so it's possible to send
    // IO requests or cancel the IO task from a synchronous context but
    // the authorative ownership of these is under
    // AndroidPeripheralIOTask
    io_bus_tx: Option<mpsc::UnboundedSender<IOCmd>>,

    // Note: since the cancellation completes asynchronously and their may
    // soon be nothing holding a reference to the session (e.g. if all
    // peripheral references are dropped) then the cancellation itself is
    // given a temporary reference to the session to ensure it stays alive
    // until complete (otherwise the weak session reference that the IO
    // task hold could fail to upgrade and then the task won't exit
    // cleanly)
    io_task_cancellation: Option<tokio::sync::oneshot::Sender<(AndroidSession)>>,
}

#[derive(Debug)]
enum IOTaskRunState {
    Running(mpsc::UnboundedSender<BackendEvent>),
    Closing(mpsc::UnboundedSender<BackendEvent>),
    Closed,
}

#[derive(Debug)]
struct AndroidPeripheralIOTask {
    // Most Android Bluetooth GATT requests complete asynchronously with an
    // initial Java method to request something and then a callback that
    // notifies completion (or an error status) and it's implicitly necessary
    // to serialize most of these requests to a single peripheral (although
    // this isn't documented, it's needed in practice not least in case
    // of repeat requests for the same thing where it wouldn't be possible
    // to distinguish results/errors)
    //
    // To handle serializing GATT requests we spawn a dedicated I/O task
    // when connecting a Peripheral to a GATT server and thereafter all
    // Android GATT requests are made via this task.
    //
    // Note: To allow awaiting on the completion of I/O requests then some
    // requests are associated with a tokio oneshot.
    //
    // Note: there are three distinct states for the IO task:
    // 1) io_bus_tx = Some() and io_task_cancellation = Some(): RUNNING
    // 2) io_bus_tx = Some() and io_task_cancellation = None: CLOSING
    // 3) io_bus_tx = None and io_task_cancellation = None: CLOSED
    //
    // Note: To reduce complexity then all code that deals with checking the
    // state of the IO task and potentially changing the state (such as
    // spawning a new task) must take this scheduler lock.
    //task_scheduler_lock: Mutex,
    io_bus_tx: Option<mpsc::UnboundedSender<IOCmd>>,

    // To stop the IO task reliably, but also block a new IO task from being
    // spawned until it has really exit then we can't just drop the io_bus_tx
    // and trust that the IO task will exit.
    //
    // We could potentially have an IORequest::Quit command but in case there
    // might be a backlog of commands we really just want to abort processing
    // any more commands.
    //
    // The IO task should be cancelled by first triggering this cancellation
    // oneshot, setting it to None then clone io_bus_tx and (outside of the
    // AndroidPeripheralInner lock) call io_bus_tx.closed().await to wait for
    // confirmation that the task has stopped. Finally retake the
    // AndroidPeripheralInner lock and if io_bus_tx.is_some() and
    // io_task_cancellation.is_none() then set io_bus_tx = None. (It's important
    // to double check these states in case something else might have also
    // been waiting and then immediately spawned a new IO task)
    //
    io_task_cancellation_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

#[derive(Debug)]
struct AndroidPeripheralInner {
    // Descriptors don't have an instance ID like services and characteristics
    // so we have to allocate unique IDs for descriptors...
    next_descriptor_handle: AtomicU32,
    state: StdRwLock<AndroidPeripheralState>,
    io: tokio::sync::Mutex<AndroidPeripheralIOTask>,
}

// Keep the concrete 'static lifetime visible to the Send check for the
// spawned I/O future (rust-lang/rust#96865).
struct DeviceRef(Global<BleDevice<'static>>);

struct IOProcessorState {
    pub queue: VecDeque<IOCmd>,

    pub pending: Option<IOCmd>, // last issued request which we expect a callback for

    // For timeouts we track a start time and duration in case we may need to pause
    // the timeout to allow for bonding/pairing (and reset the started_at time)
    pub pending_started_at: Option<Instant>,
    pub pending_timeout_duration: Duration,

    // We pause the processing of IO requests if we're waiting for a device to bond
    // (could involve user interaction)
    pub waiting_for_bond: bool,
}

impl BleSessionNativeInterface for BleSessionAPI {
    type Error = jni::errors::Error;

    fn on_permission_update<'local>(
        _env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        requested: jint, state: jint, cancelled: jboolean,
    ) -> jni::errors::Result<()> {
        if let Some(session) = AndroidSession::from_handle(session_handle) {
            let event = if state < 0 {
                BackendEvent::PermissionRequestFailed
            } else if requested == 0 {
                BackendEvent::PermissionsChanged {
                    permissions: AndroidPermission::statuses(-1, state),
                }
            } else {
                BackendEvent::PermissionRequestCompleted {
                    permissions: AndroidPermission::statuses(requested, state),
                    cancelled,
                }
            };
            let _ = session.backend_bus.send(event);
        }
        Ok(())
    }

    fn on_companion_selection_ended<'local>(
        _env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        cancelled: jboolean, reason: JString<'local>,
    ) -> jni::errors::Result<()> {
        if let Some(session) = AndroidSession::from_handle(session_handle) {
            let event = if cancelled {
                BackendEvent::PeripheralSelectionCancelled
            } else {
                BackendEvent::PeripheralSelectionFailed {
                    reason: reason.to_string(),
                }
            };
            let _ = session.backend_bus.send(event);
        }
        Ok(())
    }

    /// Whenever the user selects a device via the Companion API chooser UI then this callback is
    /// called to notify us of the selected device...
    fn on_companion_device_select<'local>(
        _env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        _device: JObject<'local>, address: JString<'local>, name: JString<'local>,
    ) -> jni::errors::Result<()> {
        debug!("Notify companion device, handle = {:?}", session_handle);
        if let Some(session) = AndroidSession::from_handle(session_handle) {
            let event = match session
                .declare_peripheral(Address::String(address.to_string()), name.to_string())
            {
                Ok(peripheral_handle) => BackendEvent::PeripheralSelected { peripheral_handle },
                Err(err) => BackendEvent::PeripheralSelectionFailed {
                    reason: err.to_string(),
                },
            };
            let _ = session.backend_bus.send(event);
        }
        Ok(())
    }

    fn on_scan_result<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        _callback_type: jint, scan_result: ScanResult<'local>, address: JString<'local>,
    ) -> jni::errors::Result<()> {
        if let Some(session) = AndroidSession::from_handle(session_handle) {
            if let Err(err) = session.handle_scan_result(env, &scan_result, &address) {
                error!("Failed to handle scan result: {err:?}");
            }
        }
        Ok(())
    }

    #[named]
    fn on_device_connection_state_change<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, connected: jboolean, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            Ok(IOCmd::ConnectionStatusNotify { connected, status })
        });
        Ok(())
    }

    #[named]
    fn on_device_bonding_state_change<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, _prev_state: jint, new_state: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            let bond_state = AndroidBondState::from(new_state);
            Ok(IOCmd::BondingStateNotify { bond_state })
        });
        Ok(())
    }

    #[named]
    fn on_device_services_discovered<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            let status = map_gatt_status(status, true);
            Ok(IOCmd::FinishDiscoverServices { status })
        });
        Ok(())
    }

    #[named]
    fn on_device_read_remote_rssi<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, rssi: jint, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            let status = map_gatt_status(status, true);
            Ok(IOCmd::FinishReadRSSI {
                rssi: rssi as i16,
                status,
            })
        });
        Ok(())
    }

    #[named]
    fn on_characteristic_read<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, characteristic_instance_id: jint, value: JByteArray<'local>,
        status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(
            env,
            session_handle,
            device_handle,
            function_name!(),
            |env| {
                let status = map_gatt_status(status, true);
                let characteristic_handle = CharacteristicHandle(characteristic_instance_id as u32);
                let value = env.convert_byte_array(value).catch(env)?;
                Ok(IOCmd::FinishReadCharacteristic {
                    characteristic_handle,
                    status,
                    value,
                })
            },
        );
        Ok(())
    }

    #[named]
    fn on_characteristic_write<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, characteristic_instance_id: jint, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            let status = map_gatt_status(status, true);
            let characteristic_handle = CharacteristicHandle(characteristic_instance_id as u32);
            Ok(IOCmd::FinishWriteCharacteristic {
                characteristic_handle,
                status,
            })
        });
        Ok(())
    }

    #[named]
    fn on_characteristic_changed<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, service_instance_id: jint, characteristic_instance_id: jint,
        value: JByteArray<'local>,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(
            env,
            session_handle,
            device_handle,
            function_name!(),
            |env| {
                let service_handle = ServiceHandle(service_instance_id as u32);
                let characteristic_handle = CharacteristicHandle(characteristic_instance_id as u32);
                let value = env.convert_byte_array(value).catch(env)?;
                Ok(IOCmd::CharacteristicNotify {
                    service_handle,
                    characteristic_handle,
                    value,
                })
            },
        );
        Ok(())
    }

    #[named]
    fn on_descriptor_read<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, descriptor_id: jint, value: JByteArray<'local>, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(
            env,
            session_handle,
            device_handle,
            function_name!(),
            |env| {
                let status = map_gatt_status(status, true);
                let descriptor_handle = DescriptorHandle(descriptor_id as u32);
                let value = env.convert_byte_array(value).catch(env)?;
                Ok(IOCmd::FinishReadDescriptor {
                    descriptor_handle,
                    status,
                    value,
                })
            },
        );
        Ok(())
    }

    #[named]
    fn on_descriptor_write<'local>(
        env: &mut Env<'local>, _this: BleSession<'local>, session_handle: AndroidSessionHandle,
        device_handle: jlong, descriptor_id: jint, status: jint,
    ) -> jni::errors::Result<()> {
        notify_io_callback_from_jni(env, session_handle, device_handle, function_name!(), |_| {
            let status = map_gatt_status(status, true);
            let descriptor_handle = DescriptorHandle(descriptor_id as u32);
            Ok(IOCmd::FinishWriteDescriptor {
                descriptor_handle,
                status,
            })
        });
        Ok(())
    }
}

impl AndroidSession {
    fn from_handle(handle: AndroidSessionHandle) -> Option<Self> {
        SESSIONS.get(&handle)?.upgrade().map(Self::wrap_inner)
    }

    fn wrap_inner(inner: Arc<AndroidSessionInner>) -> Self {
        Self { inner }
    }

    fn new_with_jni_local_frame(
        env: &mut Env, activity: &JObject, companion_chooser_request_code: Option<u32>,
        backend_bus: mpsc::UnboundedSender<BackendEvent>,
    ) -> Result<Self> {
        // Native threads use the system class loader by default. Resolve the
        // app's bridge classes and register callbacks with the Activity's loader.
        let activity_class = env.get_object_class(activity)?;
        let class_loader = activity_class.get_class_loader(env)?;
        let loader_context = LoaderContext::Loader(&class_loader);

        bindings::jni_init(env, &loader_context).catch(env)?;
        let chooser_request_code = companion_chooser_request_code.map_or(-1, |code| code as jint);
        let jsession = BleSession::new(env, activity, chooser_request_code).catch(env)?;
        let session_id = AndroidSessionHandle(NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed));
        let session = AndroidSession {
            inner: Arc::new(AndroidSessionInner {
                jvm: env.get_java_vm()?,
                _activity_ref: env.new_global_ref(activity)?,
                jsession: env.new_global_ref(&jsession)?,
                session_id,
                companion_enabled: jsession.supports_companion_picker(env).catch(env)?,
                backend_bus,
                peripheral_handles_by_mac: DashMap::new(),
                peripherals_by_handle: DashMap::new(),
                next_peripheral_handle: AtomicU32::new(1),
            }),
        };
        SESSIONS.insert(session_id, Arc::downgrade(&session.inner));
        jsession
            .set_native_session_handle(env, session_id)
            .catch(env)?;
        Ok(session)
    }

    pub fn new(
        config: &mut SessionConfig<'_>, backend_bus: mpsc::UnboundedSender<BackendEvent>,
    ) -> Result<Self> {
        let thread_id = std::thread::current().id();
        trace!("AndroidSession::new() (thread id = {thread_id:?}");

        let android_config = config
            .android
            .take()
            .expect("Missing AndroidConfig on Android");
        let AndroidConfig {
            jvm,
            activity,
            companion_chooser_request_code,
            ..
        } = android_config;

        jvm.attach_current_thread(|env| {
            Self::new_with_jni_local_frame(
                env,
                &activity,
                companion_chooser_request_code,
                backend_bus,
            )
        })
    }

    fn handle_scan_result(
        &self, env: &mut Env, scan_result: &ScanResult, address: &JString,
    ) -> Result<()> {
        let address_str = address.mutf8_chars(env).catch(env)?;
        let address_str = address_str.to_str();
        let mac = match try_u64_from_mac48_str(&address_str) {
            Some(mac) => mac,
            None => {
                return Err(Error::Other(anyhow!(
                    "Spurious device address format: {}",
                    address_str
                )))
            }
        };

        let peripheral_handle = self.peripheral_from_mac(mac)?;

        if let Some(local_name) = self
            .jsession
            .scan_result_get_local_name(env, scan_result)
            .catch(env)
            .map(optional_string)?
        {
            let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
                peripheral_handle,
                property: BackendPeripheralProperty::Name(local_name),
            });
        }
        let tx_power = self
            .jsession
            .scan_result_get_tx_power_level(env, scan_result)
            .catch(env)?;
        let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
            peripheral_handle,
            property: BackendPeripheralProperty::TxPower(tx_power as i16),
        });
        let rssi = self
            .jsession
            .scan_result_get_rssi(env, scan_result)
            .catch(env)?;
        let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
            peripheral_handle,
            property: BackendPeripheralProperty::Rssi(rssi as i16),
        });

        let n_service_uuids = self
            .jsession
            .scan_result_get_service_uuids_count(env, scan_result)
            .catch(env)?;
        if n_service_uuids > 0 {
            let mut service_uuids = vec![];
            for i in 0..n_service_uuids {
                if let Some(service_uuid) = self
                    .jsession
                    .scan_result_get_nth_service_uuid(env, scan_result, i)
                    .catch(env)
                    .map(optional_string)?
                {
                    if let Ok(uuid) = Uuid::parse_str(&service_uuid) {
                        service_uuids.push(uuid);
                    }
                }
            }

            if !service_uuids.is_empty() {
                let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
                    peripheral_handle,
                    property: BackendPeripheralProperty::ServiceIds(service_uuids),
                });
            }
        }

        let n = self
            .jsession
            .scan_result_get_specific_manufacturer_data_count(env, scan_result)
            .catch(env)?;
        if n > 0 {
            let mut data_map = HashMap::new();
            for i in 0..n {
                let manufacturer_id = self
                    .jsession
                    .scan_result_get_specific_manufacturer_data_id(env, scan_result, i)
                    .catch(env)?;
                let data = self
                    .jsession
                    .scan_result_get_specific_manufacturer_data(env, scan_result, manufacturer_id)
                    .catch(env)?;
                if !data.is_null() {
                    let data_vec = env.convert_byte_array(&data).catch(env)?;
                    data_map.insert(manufacturer_id as u16, data_vec);
                }
            }
            if !data_map.is_empty() {
                let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
                    peripheral_handle,
                    property: BackendPeripheralProperty::ManufacturerData(data_map),
                });
            }
        }

        Ok(())
    }

    fn peripheral_from_mac(&self, address: u64) -> Result<PeripheralHandle> {
        match self.peripheral_handles_by_mac.get(&address) {
            None => {
                trace!("New peripheral for mac {}", MAC(address));
                // Note: we only lookup the corresponding BluetoothDevice if the user
                // tries to connect to the Peripheral, so initially ble_device will
                // be set to None

                let backend_bus = self.backend_bus.clone();

                let peripheral_id = self.next_peripheral_handle.fetch_add(1, Ordering::SeqCst);
                let peripheral_handle = PeripheralHandle(peripheral_id);

                let android_peripheral = AndroidPeripheral {
                    //inner: Arc::new(StdRwLock::new(AndroidPeripheralInner {
                    inner: Arc::new(AndroidPeripheralInner {
                        next_descriptor_handle: AtomicU32::new(1),
                        state: StdRwLock::new(AndroidPeripheralState {
                            address,
                            //peripheral_handle,
                            ble_device: None,
                            needs_disconnect: false,

                            gatt_services: DashMap::new(),
                            gatt_characteristics: DashMap::new(),
                            gatt_descriptors: DashMap::new(),

                            io_bus_tx: None,
                            io_task_cancellation: None,
                        }),
                        io: tokio::sync::Mutex::new(AndroidPeripheralIOTask {
                            io_bus_tx: None,
                            io_task_cancellation_tx: None,
                        }),
                    }),
                };
                self.peripheral_handles_by_mac
                    .insert(address, peripheral_handle);
                self.peripherals_by_handle
                    .insert(peripheral_handle, android_peripheral);

                let _ = backend_bus.send(BackendEvent::PeripheralFound { peripheral_handle });

                let _ = backend_bus.send(BackendEvent::PeripheralPropertySet {
                    peripheral_handle,
                    property: BackendPeripheralProperty::Address(Address::MAC(MAC(address))),
                });

                Ok(peripheral_handle)
            }
            Some(peripheral_handle) => Ok(*peripheral_handle),
        }
    }

    fn android_peripheral_from_handle(
        &self, peripheral_handle: PeripheralHandle,
    ) -> Result<AndroidPeripheral> {
        match self.peripherals_by_handle.get(&peripheral_handle) {
            Some(p) => Ok(p.clone()),
            None => {
                log::error!(
                    "Spurious request with unknown peripheral handle {:?}",
                    peripheral_handle
                );
                Err(Error::InvalidStateReference)
            }
        }
    }

    fn handle_io_notification_with_env(
        env: &mut Env, state: &mut IOProcessorState, session: &AndroidSession, cmd: IOCmd,
        peripheral_handle: PeripheralHandle, ble_device: &Global<BleDevice<'static>>,
    ) -> Result<()> {
        match cmd {
            IOCmd::RequestConnect { .. } |
            //IOCmd::RequestDisconnect { .. } |
            IOCmd::ReadRSSI { .. } |
            IOCmd::RequestDiscoverServices { .. } |
            IOCmd::RequestReadCharacteristic { .. } |
            IOCmd::RequestWriteCharacteristic { .. } |
            IOCmd::RequestSubscribeCharacteristic { .. } |
            IOCmd::RequestUnsubscribeCharacteristic { .. } |
            IOCmd::RequestReadDescriptor { .. } |
            IOCmd::RequestWriteDescriptor { .. }
            => {
                unreachable!();
            },

            IOCmd::BondingStateNotify { bond_state } => {
                trace!("Bonding state notification = {:?}", bond_state);
                state.waiting_for_bond = matches!(bond_state, AndroidBondState::Bonding);

                Ok(())
            },
            IOCmd::ConnectionStatusNotify { connected, status } => {

                {
                    let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                    let mut guard = android_peripheral.state.write().unwrap();
                    guard.needs_disconnect = connected;
                }

                match state.pending {
                    Some(IOCmd::RequestConnect { .. }) => {
                        match map_gatt_status(status, true) {
                            AndroidGattStatus::Success if connected => {
                                // If Android says the device is in the process of bonding after notifying
                                // us of a connect then we want to delay any follow up requests, such
                                // as service discovery until the bonding is complete...
                                trace!("Querying device bond state");
                                let bond_state = session.jsession.get_device_bond_state(env, ble_device).catch(env)?;
                                let bond_state = AndroidBondState::from(bond_state);
                                trace!("Bonding state after connection = {:?}", bond_state);
                                state.waiting_for_bond = matches!(bond_state, AndroidBondState::Bonding);

                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::PeripheralConnected { peripheral_handle });
                            },
                            status => {
                                let error = Option::<GattError>::from(status);
                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::PeripheralConnectionFailed {
                                        peripheral_handle,
                                        error
                                    } );
                            }
                        };

                        state.pending = None;
                    }
                    _ if connected => error!("Spurious peripheral connection notification"),
                    _ => session.notify_disconnect(peripheral_handle, disconnect_error(status)),
                }

                Ok(())
            }
            IOCmd::FinishReadRSSI { rssi, status } => {
                if matches!(state.pending, Some(IOCmd::ReadRSSI { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();
                    let result_tx = if let IOCmd::ReadRSSI { result_tx, .. } = finished { result_tx } else { unreachable!() };

                    match status {
                        AndroidGattStatus::Success => {
                            let _ = session
                                .backend_bus
                                .send(BackendEvent::PeripheralPropertySet { peripheral_handle, property: BackendPeripheralProperty::Rssi(rssi) });

                            let _ = result_tx.send(Ok(rssi));
                        },
                        _ => {
                            let gatt_error = Option::<GattError>::from(status).unwrap();
                            let _ = result_tx.send(Err(Error::from(gatt_error)));
                        }
                    };

                    Ok(())
                } else {
                    Err(Error::Other(anyhow!("Spurious characteristic read notification")))
                }
            },
            IOCmd::FinishDiscoverServices { status } => {
                if matches!(state.pending, Some(IOCmd::RequestDiscoverServices { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();

                    if matches!(status, AndroidGattStatus::Success) {

                        let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;

                        let services = session.jsession.get_device_services(env, ble_device).catch(env)?;

                        session.index_services_list(env, &android_peripheral, &services)?;

                        let mut list_iter = services.iter(env)?;
                        while let Some(service) = list_iter.next(env)? {
                            let service = GattService::cast_local(env, service)?;
                            let service_handle = session.get_service_handle(env, &service)?;
                            let uuid = session.get_service_uuid(env, &service)?;
                            let _ = session.backend_bus.send(BackendEvent::GattService {
                                peripheral_handle,
                                service_handle,
                                uuid
                            });
                        }
                    }
                    let error = Option::<GattError>::from(status);
                    let _ = session
                        .backend_bus
                        .send(BackendEvent::GattServicesComplete { peripheral_handle, error });

                    Ok(())
                } else {
                    Err(Error::Other(anyhow!("Spurious discover services notification")))
                }
            },

            IOCmd::FinishReadCharacteristic { characteristic_handle, status, value } => {
                if matches!(state.pending, Some(IOCmd::RequestReadCharacteristic { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();

                    // Bit annoying to have to repeat this pattern match for the sake of being able to take state.pending
                    // without upsetting the borrow checker.
                    if let IOCmd::RequestReadCharacteristic { result_tx, service_handle, .. } = finished {

                        match status {
                            AndroidGattStatus::Success => {
                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::GattCharacteristicNotify { peripheral_handle, service_handle, characteristic_handle, value: value.clone() } );

                                let _ = result_tx.send(Ok(value));

                                Ok(())
                            },
                            _ => {
                                let gatt_error = Option::<GattError>::from(status).unwrap();
                                //let _ = result_tx.send(Err(Error::from(gatt_error)));
                                Err(Error::from(gatt_error))
                            }
                        }

                    } else {
                        unreachable!()
                    }
                } else {
                    Err(Error::Other(anyhow!("Spurious characteristic read notification")))
                }
            },
            IOCmd::CharacteristicNotify { service_handle, characteristic_handle, value } => {
                let _ = session
                    .backend_bus
                    .send(BackendEvent::GattCharacteristicNotify { peripheral_handle, service_handle, characteristic_handle, value } );

                Ok(())
            }
            IOCmd::FinishWriteCharacteristic { characteristic_handle, status } => {
                if matches!(state.pending, Some(IOCmd::RequestWriteCharacteristic { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();

                    // Bit annoying to have to repeat this pattern match for the sake of being able to take state.pending
                    // without upsetting the borrow checker.
                    if let IOCmd::RequestWriteCharacteristic { service_handle, characteristic_handle, .. } = finished {

                        match status {
                            AndroidGattStatus::Success => {
                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::GattCharacteristicWriteNotify { peripheral_handle, service_handle, characteristic_handle } );

                                //let _ = result_tx.send(Ok(value));
                                Ok(())
                            },
                            _ => {
                                let gatt_error = Option::<GattError>::from(status).unwrap();
                                //let _ = result_tx.send(Err(Error::from(gatt_error)));
                                Err(Error::from(gatt_error))
                            }
                        }

                    } else {
                        unreachable!()
                    }
                } else {
                    Err(Error::Other(anyhow!("Spurious characteristic write notification")))
                }
            }
            IOCmd::FinishReadDescriptor { descriptor_handle, status, value } => {
                if matches!(state.pending, Some(IOCmd::RequestReadDescriptor { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();

                    // Bit annoying to have to repeat this pattern match for the sake of being able to take state.pending
                    // without upsetting the borrow checker.
                    if let IOCmd::RequestReadDescriptor { result_tx, service_handle, characteristic_handle, .. } = finished {

                        match status {
                            AndroidGattStatus::Success => {
                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::GattDescriptorNotify { peripheral_handle, service_handle, characteristic_handle, descriptor_handle, value: value.clone() } );

                                let _ = result_tx.send(Ok(value));
                            },
                            _ => {
                                let gatt_error = Option::<GattError>::from(status).unwrap();
                                let _ = result_tx.send(Err(Error::from(gatt_error)));
                            }
                        };

                        Ok(())
                    } else {
                        unreachable!()
                    }
                } else {
                    Err(Error::Other(anyhow!("Spurious descriptor read notification")))
                }
            },
            IOCmd::FinishWriteDescriptor { descriptor_handle, status } => {
                // Java enables and disables notifications by writing the client
                // characteristic configuration descriptor. This callback completes
                // that request too, so the next queued operation can run.
                if matches!(state.pending, Some(IOCmd::RequestSubscribeCharacteristic { .. } |
                                                IOCmd::RequestUnsubscribeCharacteristic { .. })) {
                    state.pending = None;
                    return match Option::<GattError>::from(status) {
                        None => Ok(()),
                        Some(error) => Err(Error::from(error)),
                    };
                }

                if matches!(state.pending, Some(IOCmd::RequestWriteDescriptor { .. })) {
                    let finished = std::mem::take(&mut state.pending).unwrap();

                    // Bit annoying to have to repeat this pattern match for the sake of being able to take state.pending
                    // without upsetting the borrow checker.
                    if let IOCmd::RequestWriteDescriptor { service_handle, characteristic_handle, .. } = finished {

                        match status {
                            AndroidGattStatus::Success => {
                                let _ = session
                                    .backend_bus
                                    .send(BackendEvent::GattDescriptorWriteNotify { peripheral_handle, service_handle, characteristic_handle, descriptor_handle } );

                                //let _ = result_tx.send(Ok(value));
                                Ok(())
                            },
                            _ => {
                                let gatt_error = Option::<GattError>::from(status).unwrap();
                                //let _ = result_tx.send(Err(Error::from(gatt_error)));
                                Err(Error::from(gatt_error))
                            }
                        }
                    } else {
                        unreachable!()
                    }
                } else {
                    Err(Error::Other(anyhow!("Spurious descriptor write notification")))
                }
            }
        }
    }

    fn handle_io_notification(
        state: &mut IOProcessorState, session: &AndroidSession, cmd: IOCmd,
        peripheral_handle: PeripheralHandle, ble_device: &Global<BleDevice<'static>>,
    ) -> Result<()> {
        trace!("Handling peripheral IO notification = {cmd:?}");

        session.jvm.attach_current_thread(|env| {
            Self::handle_io_notification_with_env(
                env,
                state,
                session,
                cmd,
                peripheral_handle,
                ble_device,
            )
        })
    }

    fn handle_io_request_with_env(
        jenv: &mut Env, state: &mut IOProcessorState, session: &AndroidSession, request: IOCmd,
        peripheral_handle: PeripheralHandle, ble_device: &Global<BleDevice<'static>>,
    ) -> Result<()> {
        match request {
            IOCmd::ConnectionStatusNotify { .. } |
            IOCmd::BondingStateNotify { .. } |
            IOCmd::FinishReadRSSI { .. } |
            IOCmd::FinishDiscoverServices { .. } |
            IOCmd::FinishReadCharacteristic { .. } |
            IOCmd::FinishWriteCharacteristic { .. } |
            IOCmd::CharacteristicNotify { .. } |
            IOCmd::FinishReadDescriptor { .. } |
            IOCmd::FinishWriteDescriptor { .. }
            => {
                // These notifications are expected to be handled immediately,  not queued.
                unreachable!();
            }

            IOCmd::RequestConnect { /*result_tx*/ } => {

                // XXX: theoretically we could differentiate between a first connect and a reconnect
                // where we could re-use the existing BluetoothGatt from a previous connection but
                // considering 1) the added complexity, 2) the reduced control with
                // BluetoothGatt::connect() and 3) no documented benefit to reconnecting with connect()
                // vs connectGatt() we currently always use connectGatt().
                //
                // (This also implies that whenever we disconnect we also immediately close() the device
                //  and drop our BluetoothGatt reference.)
                //
                // Note: some developers report that there can be problems on some versions of Android
                // with trying to connect to uncached devices using autoconnect = true. Since this
                // sounds like it may relate to older versions of Android, and considering this isn't
                // a documented limitation of connectGatt, then we currently ignore this potential
                // issue. If we need to support older versions of Android (or if it's still an issue
                // with newer versions) we may need to fallback to manually retrying to connect via
                // autoconnect=false for uncached devices.

                let try_result = || -> Result<()> { // try {
                    trace!("IO Task: requesting device connect...");
                    session.jsession
                        .connect_device_gatt(jenv, ble_device, jlong::from(peripheral_handle.0), true)
                        .catch(jenv)?;

                    {
                        let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                        let mut guard = android_peripheral.state.write().unwrap();
                        guard.needs_disconnect = true;
                    }
                    trace!("IO Task: peripheral now associated with BluetoothGatt instance");

                    Ok(())
                }();
                if let Err(err) = try_result {
                    let error = if matches!(err, Error::PeripheralAccessDenied) {
                        GattError::PermissionDenied(AndroidPermission::BluetoothConnect)
                    } else {
                        GattError::GeneralFailure("Failed to initiate connection request".to_string())
                    };
                    let _ = session.backend_bus.send(BackendEvent::PeripheralConnectionFailed {
                        peripheral_handle, error: Some(error)
                    });
                    return Ok(());
                }

                // Considering that we might not have previously enabled scanning and
                // the peripheral might have been declared by the application based
                // on a saved Address so this might be the first point where we learn
                // the device's name...
                trace!("IO Task: querying device name...");
                let name = session.jsession
                    .get_device_name(jenv, ble_device)
                    .catch(jenv)
                    .map(optional_string);
                if let Ok(Some(name)) = name {
                    debug!("IO Task: got device name = {name}");
                    let _ = session
                        .backend_bus
                        .send(BackendEvent::PeripheralPropertySet {
                            peripheral_handle,
                            property: BackendPeripheralProperty::Name(name),
                        });
                }

                state.pending = Some(request);

                Ok(())
            },

            IOCmd::ReadRSSI { .. } => {
                if !session.jsession.read_device_rssi(jenv, ble_device).catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate RSSI read")));
                }

                // Note: the saved request includes a oneshot which we will
                // use to signal the completion of this request...
                state.pending = Some(request);

                Ok(())
            },

            IOCmd::RequestDiscoverServices { } => {
                if !session.jsession.discover_device_services(jenv, ble_device).catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate services discovery")));
                }

                state.pending = Some(request);

                Ok(())
            }

            IOCmd::RequestReadCharacteristic { characteristic_handle, .. } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jcharacteristic = session.gatt_characteristic_from_handle(jenv, &android_peripheral, characteristic_handle)?;

                if !session.jsession
                    .request_read_characteristic(jenv, ble_device, &jcharacteristic)
                    .catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate characteristic read")));
                }

                // Note: the saved request includes a oneshot which we will
                // use to signal the completion of this request...
                state.pending = Some(request);

                Ok(())
            },

            IOCmd::RequestWriteCharacteristic { service_handle, characteristic_handle, value, write_type } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jcharacteristic = session.gatt_characteristic_from_handle(jenv, &android_peripheral, characteristic_handle)?;

                let value_bytes = jenv.byte_array_from_slice(&value)?;
                if !session.jsession
                    .request_write_characteristic(
                        jenv, ble_device, &jcharacteristic, &value_bytes, android_write_type(write_type),
                    )
                    .catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate characteristic write")));
                }

                // For the sake of tracking the pending request, we don't want / need to keep
                // a copy of the value/data which was moved above, so we reconstuct the request
                // without the data...
                state.pending = Some(IOCmd::RequestWriteCharacteristic { service_handle, characteristic_handle, value: vec![], write_type });

                Ok(())
            },

            IOCmd::RequestSubscribeCharacteristic { characteristic_handle } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jcharacteristic = session.gatt_characteristic_from_handle(jenv, &android_peripheral, characteristic_handle)?;
                if !session.jsession
                    .request_subscribe_characteristic(jenv, ble_device, &jcharacteristic)
                    .catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate subscription to characteristic")));
                }

                state.pending = Some(request);

                Ok(())
            },

            IOCmd::RequestUnsubscribeCharacteristic { characteristic_handle } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jcharacteristic = session.gatt_characteristic_from_handle(jenv, &android_peripheral, characteristic_handle)?;
                if !session.jsession
                    .request_unsubscribe_characteristic(jenv, ble_device, &jcharacteristic)
                    .catch(jenv)?
                {

                    return Err(Error::Other(anyhow!("Failed to initiate unsubscribe from characteristic")));
                }

                state.pending = Some(request);

                Ok(())
            },

            IOCmd::RequestReadDescriptor { service_handle, characteristic_handle, descriptor_handle, .. } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jdescriptor = session.gatt_descriptor_from_handle(jenv, &android_peripheral, descriptor_handle)?;

                if !session.jsession
                    .request_read_descriptor(jenv, ble_device, &jdescriptor)
                    .catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate descriptor read")));
                }

                // Note: the saved request includes a oneshot which we will
                // use to signal the completion of this request...
                state.pending = Some(request);

                Ok(())
            },

            IOCmd::RequestWriteDescriptor { service_handle, characteristic_handle, descriptor_handle, value } => {
                let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
                let jdescriptor = session.gatt_descriptor_from_handle(jenv, &android_peripheral, descriptor_handle)?;

                let value_bytes = jenv.byte_array_from_slice(&value)?;
                if !session.jsession
                    .request_write_descriptor(jenv, ble_device, &jdescriptor, &value_bytes)
                    .catch(jenv)?
                {
                    return Err(Error::Other(anyhow!("Failed to initiate descriptor write")));
                }

                // For the sake of tracking the pending request, we don't want / need to keep
                // a copy of the value/data which was moved above, so we reconstuct the request
                // without the data...
                state.pending = Some(IOCmd::RequestWriteDescriptor { service_handle, characteristic_handle, descriptor_handle, value: vec![] });

                Ok(())
            }
        }
    }

    fn handle_io_request(
        state: &mut IOProcessorState, session: &AndroidSession, request: IOCmd,
        peripheral_handle: PeripheralHandle, ble_device: &Global<BleDevice<'static>>,
    ) -> Result<()> {
        trace!("Handling peripheral IO request = {request:?}");

        session.jvm.attach_current_thread(|env| {
            Self::handle_io_request_with_env(
                env,
                state,
                session,
                request,
                peripheral_handle,
                ble_device,
            )
        })
    }

    async fn run_peripheral_io_task_command_loop<'a>(
        peripheral_handle: PeripheralHandle,
        //io_bus: mpsc::UnboundedReceiver<IORequest>,
        mut cmd_stream: Pin<&'a mut Fuse<UnboundedReceiverStream<IOCmd>>>,
        weak_session_inner: Weak<AndroidSessionInner>,
        ble_device: &DeviceRef,
        mut cancellation: tokio::sync::oneshot::Receiver<AndroidSession>,
    ) -> (
        Pin<&'a mut Fuse<UnboundedReceiverStream<IOCmd>>>,
        Result<()>,
    ) {
        let mut state = IOProcessorState {
            queue: VecDeque::new(),

            pending: None,
            pending_started_at: None,
            pending_timeout_duration: Duration::from_secs(5),

            waiting_for_bond: false,
        };

        let timeout = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(timeout);

        //let cmd_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(io_bus).fuse();
        //tokio::pin!(cmd_stream);
        loop {
            // TODO: support request timeouts

            tokio::select! {
                Some(cmd) = cmd_stream.next() => {
                    let session =  {
                        let android_session_inner = weak_session_inner.upgrade();
                        if android_session_inner.is_none() {
                            //let io_bus = cmd_stream.into_inner().into_inner();
                            return (cmd_stream, Err(Error::Other(anyhow!("peripheral IO task failed to upgrade session reference"))));
                        }

                        AndroidSession::wrap_inner(android_session_inner.unwrap())
                    };

                    // Requests just get queued to ensure they are processed sequentially and
                    // notifications (which may complete an in-progress) request are handled
                    // immediately...
                    match cmd {
                        IOCmd::RequestConnect { .. } |
                        //IOCmd::RequestDisconnect { .. } |
                        IOCmd::ReadRSSI { .. } |
                        IOCmd::RequestDiscoverServices { .. } |
                        IOCmd::RequestReadCharacteristic { .. } |
                        IOCmd::RequestWriteCharacteristic { .. } |
                        IOCmd::RequestSubscribeCharacteristic { .. } |
                        IOCmd::RequestUnsubscribeCharacteristic { .. } |
                        IOCmd::RequestReadDescriptor { .. } |
                        IOCmd::RequestWriteDescriptor { .. }
                        => {
                            state.queue.push_back(cmd);
                        },
                        IOCmd::ConnectionStatusNotify { .. } |
                        IOCmd::BondingStateNotify { .. } |
                        IOCmd::FinishReadRSSI { .. } |
                        IOCmd::FinishDiscoverServices { .. } |
                        IOCmd::FinishReadCharacteristic { .. } |
                        IOCmd::FinishWriteCharacteristic { .. } |
                        IOCmd::CharacteristicNotify { .. } |
                        IOCmd::FinishReadDescriptor { .. } |
                        IOCmd::FinishWriteDescriptor { .. }
                        => {
                            if let Err(err) = AndroidSession::handle_io_notification(&mut state, &session, cmd, peripheral_handle, &ble_device.0) {
                                error!("IO Task: Failed to handle callback / notification: {err}");
                                // XXX: we should probably check for certain errors and in some cases
                                // abort the IO loop and disconnect / close the device
                            }
                        }
                    }

                }
                () = &mut timeout => {

                }
                cancel = &mut cancellation => {
                    match cancel {
                        Err(err) => {
                            //debug!("Peripheral IO task has been cancelled (cancellation TX dropped)");
                            //let io_bus = cmd_stream.into_inner().into_inner();
                            return (cmd_stream, Err(Error::Other(anyhow!("Peripheral IO task: cancellation TX was dropped"))));
                        },
                        Ok(_) => {
                            debug!("Peripheral IO task has been cancelled (explicitly)");
                            //let io_bus = cmd_stream.into_inner().into_inner();
                            return (cmd_stream, Ok(()));
                        }
                    }
                    //break;
                }
                else => {
                    //debug!("Peripheral IO task stream ended");
                    //let io_bus = cmd_stream.into_inner().into_inner();
                    return (cmd_stream, Err(Error::Other(anyhow!("Peripheral IO task: command stream ended"))));
                    //break;
                }
            }

            loop {
                if state.pending.is_some() {
                    break;
                }
                if state.waiting_for_bond {
                    break;
                }
                let request = match state.queue.pop_front() {
                    Some(r) => r,
                    None => break,
                };

                let session = {
                    let android_session_inner = weak_session_inner.upgrade();
                    if android_session_inner.is_none() {
                        //let io_bus = cmd_stream.into_inner().into_inner();
                        return (
                            cmd_stream,
                            Err(Error::Other(anyhow!(
                                "peripheral IO task failed to upgrade session reference"
                            ))),
                        );
                    }

                    AndroidSession::wrap_inner(android_session_inner.unwrap())
                };

                if let Err(err) = Self::handle_io_request(
                    &mut state,
                    &session,
                    request,
                    peripheral_handle,
                    &ble_device.0,
                ) {
                    if matches!(err, Error::PeripheralAccessDenied) {
                        session.notify_disconnect(
                            peripheral_handle,
                            Some(GattError::PermissionDenied(
                                AndroidPermission::BluetoothConnect,
                            )),
                        );
                        return (cmd_stream, Ok(()));
                    }
                    error!("IO Task: Failed to execute IO request: {err}");
                    // XXX: we should probably check for certain errors and in some cases
                    // abort the IO loop and disconnect / close the device
                }
            }
        }
    }

    fn notify_disconnect(&self, peripheral_handle: PeripheralHandle, error: Option<GattError>) {
        trace!("notify_disconnect");

        self.peripheral_drop_gatt_state(peripheral_handle);
        let _ = self
            .inner
            .backend_bus
            .send(BackendEvent::PeripheralDisconnected {
                peripheral_handle,
                error,
            });
    }

    async fn disconnect_and_close(
        peripheral_handle: PeripheralHandle, weak_session_inner: Weak<AndroidSessionInner>,
        mut cmd_stream: Pin<&mut Fuse<UnboundedReceiverStream<IOCmd>>>, ble_device: DeviceRef,
    ) -> Result<()> {
        let session = {
            let android_session_inner = weak_session_inner.upgrade();
            if android_session_inner.is_none() {
                return Err(Error::Other(anyhow!(
                    "peripheral IO task failed to upgrade session reference for GATT clean up"
                )));
            }

            AndroidSession::wrap_inner(android_session_inner.unwrap())
        };

        let android_peripheral = session.android_peripheral_from_handle(peripheral_handle)?;
        let needs_disconnect = android_peripheral.state.read().unwrap().needs_disconnect;

        if needs_disconnect && session.has_connect_permission() {
            // Note: we call BluetoothGatt.disconnect() even if the device is not connected,
            // to potentially cancel any pending connection request, or in case the device has
            // connected and we just haven't recieved the notification yet.

            session.jvm.attach_current_thread(|env| {
                session
                    .jsession
                    .disconnect_device_gatt(env, &ble_device.0)
                    .catch(env)
            })?;

            // Wait for the disconnect notification...
            // XXX: In case Android doesn't send a notification if we are already disconnected
            // we have a timeout
            let timeout = tokio::time::sleep(Duration::from_secs(15));
            tokio::pin!(timeout);

            loop {
                trace!("Waiting for disconnect notification before closing device");

                tokio::select! {
                    Some(request) = cmd_stream.next() => {
                        match request {
                            IOCmd::ConnectionStatusNotify { connected, status } => {
                                if !connected {
                                    session.notify_disconnect(peripheral_handle, disconnect_error(status));
                                    break;
                                } else {
                                    // If we are asked to cancel a pending connection I suppose it's possible we might get
                                    // a connect notification if we connect just before the request to disconnect and
                                    // we should still expect a future disconnect notification (so we don't clear
                                    // state.pending here)
                                    warn!("Spurious connect notification after requesting disconnect");
                                }
                            }
                            _ => {
                                warn!("Ignoring IO while waiting for disconnect");
                            }
                        }
                    }
                    () = &mut timeout => {
                        warn!("Timeout waiting for peripheral disconnect");
                        session.notify_disconnect(peripheral_handle, None);
                        break;
                    }
                    else => {
                        //debug!("Peripheral IO task stream ended");
                        error!("IO Task: couldn't wait for disconnect (IO channel closed)");
                        session.notify_disconnect(peripheral_handle, None);
                        break;
                    }
                }
            }
        }

        session.jvm.attach_current_thread(|env| {
            session
                .jsession
                .close_device_gatt(env, &ble_device.0)
                .catch(env)
        })?;

        android_peripheral.state.write().unwrap().needs_disconnect = false;
        debug!("IO Task: peripheral has closed BluetoothGatt instance");

        Ok(())
    }

    // Note: this task is not cancellation safe (since we rely on a clean exit to
    // handle disconnecting / closing the device GATT) so we don't use tokio's
    // JoinHandle::abort() API when we want to stop the task, instead we use a
    // oneshot to signal that we want to cancel the task.
    async fn run_peripheral_io_task(
        peripheral_handle: PeripheralHandle, io_bus: mpsc::UnboundedReceiver<IOCmd>,
        weak_session_inner: Weak<AndroidSessionInner>, ble_device: DeviceRef,
        cancellation: tokio::sync::oneshot::Receiver<AndroidSession>,
    ) {
        trace!("Starting I/O task for peripheral {:?}", peripheral_handle);
        let cmd_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(io_bus).fuse();
        tokio::pin!(cmd_stream);

        let cmd_stream = match AndroidSession::run_peripheral_io_task_command_loop(
            peripheral_handle,
            cmd_stream,
            weak_session_inner.clone(),
            &ble_device,
            cancellation,
        )
        .await
        {
            (cmd_stream, Ok(_)) => {
                debug!("Peripheral IO task loop finished cleanly");
                cmd_stream
            }
            (cmd_stream, Err(err)) => {
                error!("Peripheral IO task loop quit with an error: {}", err);
                cmd_stream
            }
        };

        trace!(
            "Finished I/O task processing for peripheral {:?}",
            peripheral_handle
        );
        trace!("Closing device GATT");
        match AndroidSession::disconnect_and_close(
            peripheral_handle,
            weak_session_inner,
            cmd_stream,
            ble_device,
        )
        .await
        {
            Ok(_) => {
                debug!("Cleaned up GATT state for peripheral")
            }
            Err(err) => {
                error!(
                    "Failed to gracefully clean up GATT state for peripheral: {}",
                    err
                )
            }
        }
    }

    fn cancel_peripheral_io_task(&self, peripheral_handle: PeripheralHandle) -> Result<()> {
        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;

        let mut guard = android_peripheral.state.write().unwrap();

        // Tell any IO task to quit. This will complete asynchronously. Before the IO task really
        // quits then it will effectively call BluetoothGatt.close() to disconnect and remove
        // our gatt callbacks.
        //
        // Note: the authorative io_bus_tx is actually stored under android_peripheral.io and in case
        // we need to start a new IO task to re-connect we will be able to use the authoritive state
        // to also confirm that any old task has finished before starting a new one.
        if let Some(cancellation) = std::mem::take(&mut guard.io_task_cancellation) {
            trace!("Cancelling IO task for peripheral {peripheral_handle:?}");
            // Send the cancellation a temporary reference to the session to ensure it stays
            // alive until the IO task has cleaned up + quit...
            cancellation.send(self.clone());

            guard.io_bus_tx = None;
        }

        Ok(())
    }

    // Make sure we've got a BluetoothDevice for our peripheral and a spawned IO task
    // that will manage a queue of IO requests to ensure we serialize GATT requests
    // via the Android API
    //
    // (NB: we don't keep BluetoothDevice references for every peripheral discovered via
    // advertising packets - we only need a device once an application is interested in
    // connecting to the peripheral)
    //
    // Note: This doesn't initiate a connectGatt, so any newly constructed BleDevice
    // won't yet have any associated `connectedGatt` state/callbacks.
    //
    async fn ensure_peripheral_binding_and_io_task(
        &self, peripheral_handle: PeripheralHandle,
    ) -> Result<mpsc::UnboundedSender<IOCmd>> {
        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;

        debug!("ensure_peripheral_binding_and_io_task");

        // NB: An IO task is represented by an unbounded channel and a oneshot for
        // cancellation. Referenced as io_bus_tx and io_task_cancellation_tx.
        //
        // We keep _two_ clones of the the TX/sender ends of both of
        // these; one pair stored under android_peripheral.state with a synchronous
        // lock and one pair store under android_peripheral.io with an aync lock.
        //
        // The .state pair are accessible from a synchronous context so that we
        // can request the task to quit from a synchronous context (Drop). At the
        // same time as cancelling, then the .state pair are cleared (set to None)
        // (See peripheral_drop_gatt_state)
        //
        // The .io pair aren't accessible in a synchronous context and aren't cleared
        // when an application peripheral is dropped. This means if the application
        // re-discoveres and decides to re-use the same peripheral we can recognise that
        // the peripheral was previously associated with an IO task, and we can
        // confirm that it has really closed (or wait if necessary) before starting
        // a new IO task.

        let mut io_guard = android_peripheral.io.lock().await;

        // There are essentially three states we need to consider here:
        //
        // RUNNING: state.io_bus_tx.is_some() (also implies io.io_bus_tx.is_some())
        // CLOSING: state.io_bus_tx.is_none() and io.io_bus_tx.is_some()
        // CLOSED: io.io_bus_tx.is_none() (also implies state.io_bus_tx.is_none())

        let mac = {
            let state_guard = android_peripheral.state.read().unwrap();

            if let Some(ref io_bus_tx) = state_guard.io_bus_tx {
                // RUNNING
                return Ok(io_bus_tx.clone());
            }

            state_guard.address
        };

        if let Some(ref io_bus_tx) = io_guard.io_bus_tx {
            // CLOSING
            // We assume that at this point something else has already requested any
            // pre-existing IO task to exit via io_task_cancellation_tx.send(())
            debug!("Waiting for IO task to exit...");
            io_bus_tx.closed().await;
            io_guard.io_bus_tx = None;
            io_guard.io_task_cancellation_tx = None;
            // CLOSED
        }

        // If not, look up a device, register a connection handler and associate both
        // with the android_peripheral...

        let (io_bus_tx, io_bus_rx, global_device_ref, io_cancellation_rx) =
            self.jvm.attach_current_thread::<_, _, Error>(|jenv| {
                let address_str = MAC(mac).to_string(); // Will format in uppercase as Android expects
                debug!("calling get_device_for_address with addr = {address_str}");

                let address_jstr = jenv.new_string(address_str)?;

                let ble_device_ref = self
                    .jsession
                    .get_device_for_address(jenv, &address_jstr, jlong::from(peripheral_handle.0))
                    .catch(jenv)?;

                let global_device_ref: Global<BleDevice<'static>> =
                    jenv.new_global_ref(ble_device_ref)?;

                let (io_bus_tx, io_bus_rx) = mpsc::unbounded_channel();
                let (io_cancellation_tx, io_cancellation_rx) = tokio::sync::oneshot::channel();

                {
                    let mut android_peripheral_guard = android_peripheral.state.write().unwrap();

                    android_peripheral_guard.ble_device =
                        Some(jenv.new_global_ref(&global_device_ref)?);
                    android_peripheral_guard.io_bus_tx = Some(io_bus_tx.clone());
                    android_peripheral_guard.io_task_cancellation = Some(io_cancellation_tx);

                    debug!("associated BluetoothDevice with peripheral and spawning IO task");
                }

                // Only give the IO task a weak reference to the session to avoid a ref cycle...

                Ok((io_bus_tx, io_bus_rx, global_device_ref, io_cancellation_rx))
            })?;

        let thread_id = std::thread::current().id();
        trace!("About to spawn new IO task from thread id = {thread_id:?}");
        let weak_session_inner = Arc::downgrade(&self.inner);
        tokio::spawn(AndroidSession::run_peripheral_io_task(
            peripheral_handle,
            io_bus_rx,
            weak_session_inner,
            DeviceRef(global_device_ref),
            io_cancellation_rx,
        ));

        Ok(io_bus_tx)
    }

    pub(crate) fn permission_status(
        &self, permission: AndroidPermission,
    ) -> Result<crate::PermissionStatus> {
        self.jvm.attach_current_thread(|env| {
            let state = self.jsession.permission_state(env).catch(env)?;
            Ok(permission.status(state))
        })
    }

    pub(crate) fn request_permissions(&self, permissions: &[AndroidPermission]) -> Result<()> {
        let mask = AndroidPermission::request_mask(permissions)?;
        self.jvm.attach_current_thread(|env| {
            match self.jsession.request_permissions(env, mask).catch(env)? {
                0 => Ok(()),
                -1 => Err(Error::PermissionRequestInProgress),
                missing => {
                    let permission = permissions
                        .iter()
                        .find(|&&p| p as i32 & missing != 0)
                        .ok_or(Error::InvalidPermissionRequest)?;
                    Err(Error::PermissionNotDeclared(*permission))
                }
            }
        })
    }

    pub(crate) fn refresh_permissions(&self) -> Result<()> {
        self.jvm
            .attach_current_thread(|env| self.jsession.refresh_permissions(env).catch(env))
    }

    fn require_connect(&self) -> Result<()> {
        self.jvm.attach_current_thread(|env| {
            if self
                .jsession
                .check_bluetooth_connect_permission(env)
                .catch(env)?
            {
                Ok(())
            } else {
                Err(Error::PermissionDenied(AndroidPermission::BluetoothConnect))
            }
        })
    }

    // A rejected JNI call can drop the pending read before its completion
    // callback. Recheck the grant before reporting a channel error.
    async fn gatt_response<T>(
        &self, oneshot_rx: tokio::sync::oneshot::Receiver<Result<T>>,
    ) -> Result<T> {
        match oneshot_rx.await {
            Ok(result) => result,
            Err(err) => {
                self.require_connect()?;
                Err(err.into())
            }
        }
    }

    // Incoming callbacks must still reach the IO task after revocation.
    fn gatt_request_bus(&self, handle: PeripheralHandle) -> Result<mpsc::UnboundedSender<IOCmd>> {
        self.require_connect()?;
        self.get_peripheral_io_task_bus(handle)
    }

    fn get_peripheral_io_task_bus(
        &self, peripheral_handle: PeripheralHandle,
    ) -> Result<mpsc::UnboundedSender<IOCmd>> {
        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;

        debug!("get_peripheral_io_task_bus");

        let state_guard = android_peripheral.state.read().unwrap();

        if let Some(ref io_bus_tx) = state_guard.io_bus_tx {
            // RUNNING
            Ok(io_bus_tx.clone())
        } else {
            // XXX: note quite sure what error to throw here?
            // If the IO task was shut down gracefully and reported as disconnected then the
            // frontend shouldn't call through to us for GATT requests when it knows we're
            // disconnected.
            Err(Error::InvalidStateReference)
        }
    }

    fn get_ble_device(
        &self, jenv: &mut Env, android_peripheral: &AndroidPeripheral,
    ) -> Result<Global<BleDevice<'static>>> {
        debug!("get_ble_device");

        let state_guard = android_peripheral.state.read().unwrap();
        match state_guard.ble_device {
            Some(ref ble_device) => Ok(jenv.new_global_ref(ble_device)?),
            None => {
                // Would likely represent an internal bug, since we shouldn't be dealing with
                // requests that need a BleDevice if we are disconnected
                Err(Error::InvalidStateReference)
            }
        }
    }

    fn gatt_service_from_handle(
        &self, jenv: &mut Env, android_peripheral: &AndroidPeripheral,
        service_handle: ServiceHandle,
    ) -> Result<Global<GattService<'static>>> {
        // Only need a 'read' lock since the DashMap has interior mutability.
        let guard = android_peripheral.state.read().unwrap();

        let gatt_service = guard.gatt_services.get(&service_handle);
        match gatt_service {
            Some(gatt_service) => Ok(jenv.new_global_ref(gatt_service.value())?),
            None => {
                warn!("Request made with invalid service handle");
                Err(Error::InvalidStateReference)
            }
        }
    }

    fn gatt_characteristic_from_handle(
        &self, jenv: &mut Env, android_peripheral: &AndroidPeripheral,
        characteristic_handle: CharacteristicHandle,
    ) -> Result<Global<GattCharacteristic<'static>>> {
        // Only need a 'read' lock since the DashMap has interior mutability.
        let guard = android_peripheral.state.read().unwrap();

        let result = match guard.gatt_characteristics.get(&characteristic_handle) {
            Some(gatt_characteristic) => Ok(jenv.new_global_ref(gatt_characteristic.value())?),
            None => {
                warn!("Request made with invalid characteristic handle");
                Err(Error::InvalidStateReference)
            }
        };

        result
    }

    fn gatt_descriptor_from_handle(
        &self, jenv: &mut Env, android_peripheral: &AndroidPeripheral,
        descriptor_handle: DescriptorHandle,
    ) -> Result<Global<GattDescriptor<'static>>> {
        // Only need a 'read' lock since the DashMap has interior mutability.
        let guard = android_peripheral.state.read().unwrap();

        let result = match guard.gatt_descriptors.get(&descriptor_handle) {
            Some(gatt_descriptor) => Ok(jenv.new_global_ref(gatt_descriptor.value())?),
            None => {
                warn!("Request made with invalid descriptor handle");
                Err(Error::InvalidStateReference)
            }
        };

        // NB: we explicitly assign to `result` to ensure the temporary lock guard
        // is dropped before returning the result (will get a compiler error otherwise)
        result
    }

    fn get_service_handle(&self, jenv: &mut Env, service: &GattService) -> Result<ServiceHandle> {
        let id = self
            .jsession
            .get_service_instance_id(jenv, service)
            .catch(jenv)?;
        Ok(ServiceHandle(id as u32))
    }

    fn get_service_uuid(&self, jenv: &mut Env, service: &GattService) -> Result<Uuid> {
        let uuid = self.jsession.get_service_uuid(jenv, service).catch(jenv)?;
        Ok(Uuid::parse_str(&uuid.try_to_string(jenv)?)?)
    }

    fn index_services_list(
        &self, jenv: &mut Env, android_peripheral: &AndroidPeripheral, services: &JList,
    ) -> Result<()> {
        // Only need a 'read' lock since the DashMap has interior mutability.
        let guard = android_peripheral.state.read().unwrap();

        let mut list_iter = services.iter(jenv)?;
        while let Some(service) = list_iter.next(jenv)? {
            let service = GattService::cast_local(jenv, service)?;
            let service_handle = self.get_service_handle(jenv, &service)?;
            if !guard.gatt_services.contains_key(&service_handle) {
                let global_ref = jenv.new_global_ref(service)?;
                guard.gatt_services.insert(service_handle, global_ref);
            }
        }

        Ok(())
    }

    fn get_characteristic_handle(
        &self, jenv: &mut Env, characteristic: &GattCharacteristic,
    ) -> Result<CharacteristicHandle> {
        let id = self
            .jsession
            .get_characteristic_instance_id(jenv, characteristic)
            .catch(jenv)?;
        debug!("Created new characteristic handle {id}");
        Ok(CharacteristicHandle(id as u32))
    }

    fn get_characteristic_uuid(
        &self, jenv: &mut Env, characteristic: &GattCharacteristic,
    ) -> Result<Uuid> {
        let uuid = self
            .jsession
            .get_characteristic_uuid(jenv, characteristic)
            .catch(jenv)?;
        Ok(Uuid::parse_str(&uuid.try_to_string(jenv)?)?)
    }

    fn get_characteristic_properties(
        &self, jenv: &mut Env, characteristic: &GattCharacteristic,
    ) -> Result<CharacteristicProperties> {
        let props = self
            .jsession
            .get_characteristic_properties(jenv, characteristic)
            .catch(jenv)?;
        Ok(CharacteristicProperties::from_bits_truncate(props as u32))
    }

    // Note: Since descriptors don't have an instance ID (like services and characteristics)
    // we ask Java to associate a unique ID with each BluetoothGattDescriptor that can be
    // used with JNI
    fn get_descriptor_handle(
        &self, jenv: &mut Env, ble_device: &BleDevice, descriptor: &GattDescriptor,
    ) -> Result<DescriptorHandle> {
        let id = self
            .jsession
            .get_descriptor_id(jenv, ble_device, descriptor)
            .catch(jenv)?;
        Ok(DescriptorHandle(id as u32))
    }

    fn get_descriptor_uuid(&self, jenv: &mut Env, descriptor: &GattDescriptor) -> Result<Uuid> {
        let uuid = self
            .jsession
            .get_descriptor_uuid(jenv, descriptor)
            .catch(jenv)?;
        Ok(Uuid::parse_str(&uuid.try_to_string(jenv)?)?)
    }
}

/*
Ref: https://android.googlesource.com/platform/external/bluetooth/bluedroid/+/adc9f28ad418356cb81640059b59eee4d862e6b4/stack/include/gatt_api.h#54

#define  GATT_SUCCESS                        0x00
#define  GATT_INVALID_HANDLE                 0x01
#define  GATT_READ_NOT_PERMIT                0x02
#define  GATT_WRITE_NOT_PERMIT               0x03
#define  GATT_INVALID_PDU                    0x04
#define  GATT_INSUF_AUTHENTICATION           0x05
#define  GATT_REQ_NOT_SUPPORTED              0x06
#define  GATT_INVALID_OFFSET                 0x07
#define  GATT_INSUF_AUTHORIZATION            0x08
#define  GATT_PREPARE_Q_FULL                 0x09
#define  GATT_NOT_FOUND                      0x0a
#define  GATT_NOT_LONG                       0x0b
#define  GATT_INSUF_KEY_SIZE                 0x0c
#define  GATT_INVALID_ATTR_LEN               0x0d
#define  GATT_ERR_UNLIKELY                   0x0e
#define  GATT_INSUF_ENCRYPTION               0x0f
#define  GATT_UNSUPPORT_GRP_TYPE             0x10
#define  GATT_INSUF_RESOURCE                 0x11
#define  GATT_ILLEGAL_PARAMETER              0x87
#define  GATT_NO_RESOURCES                   0x80
#define  GATT_INTERNAL_ERROR                 0x81
#define  GATT_WRONG_STATE                    0x82
#define  GATT_DB_FULL                        0x83
#define  GATT_BUSY                           0x84
#define  GATT_ERROR                          0x85
#define  GATT_CMD_STARTED                    0x86
#define  GATT_PENDING                        0x88
#define  GATT_AUTH_FAIL                      0x89
#define  GATT_MORE                           0x8a
#define  GATT_INVALID_CFG                    0x8b
#define  GATT_SERVICE_STARTED                0x8c
#define  GATT_ENCRYPED_MITM                  GATT_SUCCESS
#define  GATT_ENCRYPED_NO_MITM               0x8d
#define  GATT_NOT_ENCRYPTED                  0x8e
#define  GATT_CONGESTED                      0x8f
                                             /* 0xE0 ~ 0xFC reserved for future use */
#define  GATT_CCC_CFG_ERR                    0xFD /* Client Characteristic Configuration Descriptor Improperly Configured */
#define  GATT_PRC_IN_PROGRESS                0xFE /* Procedure Already in progress */
#define  GATT_OUT_OF_RANGE                   0xFF /* Attribute value out of range */

*/

#[derive(Debug)]
enum AndroidGattStatus {
    Success,             // 0x00
    InvalidHandle,       // 0x01
    ReadNotPermit,       // 0x02
    WriteNotPermit,      // 0x03
    InvalidPdu,          // 0x04
    InsufAuthentication, // 0x05
    ReqNotSupported,     // 0x06
    InvalidOffset,       // 0x07
    InsufAuthorization,  // 0x08
    PrepareQueueFull,    // 0x09
    NotFound,            // 0x0a
    NotLong,             // 0x0b
    InsufKeySize,        // 0x0c
    InvalidAttrLen,      // 0x0d
    ErrUnlikely,         // 0x0e
    InsufEncryption,     // 0x0f
    UnsupportedGrpType,  // 0x10
    InsufResource,       // 0x11
    IllegalParameter,    // 0x87
    NoResources,         // 0x80
    InternalError,       // 0x81
    WrongState,          // 0x82
    DbFull,              // 0x83
    Busy,                // 0x84
    Error,               // 0x85
    CmdStarted,          // 0x86
    Pending,             // 0x88
    AuthFail,            // 0x89
    More,                // 0x8a
    InvalidCfg,          // 0x8b
    ServiceStarted,      // 0x8c
    EncrypedMitm,        // GTT_SUCCESS (XXX: indistinguishable!)
    EncrypedNoMitm,      // 0x8d
    NotEncrypted,        // 0x8e
    Congested,           // 0x8f

    /*, //FC reserved for future use */
    DescriptorCfgErr, // 0xFD /* Client Characteristic Configuration Descriptor Improperly Configured */
    PrcInProgress,    // 0xFE /* Procedure Already in progress */
    OutOfRange,       // 0xFF /* Attribute value out of range */

    UnknownError,
}

// Android reports HCI termination reasons in onConnectionStateChange.
// Only interpret them as orderly shutdown for an established connection,
// never for a failed connect or a characteristic/descriptor operation.
fn disconnect_error(status: jint) -> Option<GattError> {
    match status {
        0 | 0x13 | 0x16 => None, // success, peer user, local host
        _ => Some(GattError::GeneralFailure(format!(
            "Android disconnect status {status:#x}"
        ))),
    }
}

const fn map_gatt_status(status: jint, zero_success: bool) -> AndroidGattStatus {
    match status {
        0x00 => {
            if zero_success {
                AndroidGattStatus::Success
            } else {
                AndroidGattStatus::EncrypedMitm
            }
        }

        0x01 => AndroidGattStatus::InvalidHandle,
        0x02 => AndroidGattStatus::ReadNotPermit,
        0x03 => AndroidGattStatus::WriteNotPermit,
        0x04 => AndroidGattStatus::InvalidPdu,
        0x05 => AndroidGattStatus::InsufAuthentication,
        0x06 => AndroidGattStatus::ReqNotSupported,
        0x07 => AndroidGattStatus::InvalidOffset,
        0x08 => AndroidGattStatus::InsufAuthorization,
        0x09 => AndroidGattStatus::PrepareQueueFull,
        0x0a => AndroidGattStatus::NotFound,
        0x0b => AndroidGattStatus::NotLong,
        0x0c => AndroidGattStatus::InsufKeySize,
        0x0d => AndroidGattStatus::InvalidAttrLen,
        0x0e => AndroidGattStatus::ErrUnlikely,
        0x0f => AndroidGattStatus::InsufEncryption,
        0x10 => AndroidGattStatus::UnsupportedGrpType,
        0x11 => AndroidGattStatus::InsufResource,
        0x87 => AndroidGattStatus::IllegalParameter,
        0x80 => AndroidGattStatus::NoResources,
        0x81 => AndroidGattStatus::InternalError,
        0x82 => AndroidGattStatus::WrongState,
        0x83 => AndroidGattStatus::DbFull,
        0x84 => AndroidGattStatus::Busy,
        0x85 => AndroidGattStatus::Error,
        0x86 => AndroidGattStatus::CmdStarted,
        0x88 => AndroidGattStatus::Pending,
        0x89 => AndroidGattStatus::AuthFail,
        0x8a => AndroidGattStatus::More,
        0x8b => AndroidGattStatus::InvalidCfg,
        0x8c => AndroidGattStatus::ServiceStarted,
        0x8d => AndroidGattStatus::EncrypedNoMitm,
        0x8e => AndroidGattStatus::NotEncrypted,
        0x8f => AndroidGattStatus::Congested,

        /*, //FC reserved for future use */
        0xFD => AndroidGattStatus::DescriptorCfgErr,
        0xFE => AndroidGattStatus::PrcInProgress,
        0xFF => AndroidGattStatus::OutOfRange,

        _ => AndroidGattStatus::UnknownError,
    }
}

fn notify_io_callback_from_jni<F>(
    env: &mut jni::Env,
    session_handle: AndroidSessionHandle,
    device_handle: jlong, // u32 peripheral handle
    function_name_debug: &str,
    func: F,
) where
    F: FnOnce(&mut jni::Env) -> Result<IOCmd>,
{
    // Report I/O errors here so they don't escape into Android's callback thread.
    if let Some(session) = AndroidSession::from_handle(session_handle) {
        let peripheral_handle = PeripheralHandle(device_handle as u32);
        let io_bus_tx = match session.get_peripheral_io_task_bus(peripheral_handle) {
            Ok(io_bus_tx) => io_bus_tx,
            Err(err) => {
                error!(
                    "JNI callback {function_name_debug} failed to map device handle to peripheral: {err}"
                );
                return;
            }
        };
        match func(env) {
            Ok(cmd) => {
                trace!("Sending IO notification ({cmd:?}) from {function_name_debug}");

                if let Err(send_err) = io_bus_tx.send(cmd) {
                    error!("JNI callback {function_name_debug} failed to send notification due to IO bus send error: {send_err:?}");

                    // XXX: If there's no running IO task should we try to trigger a disconnect/close somehow?
                }
            }
            Err(err) => {
                error!(
                    "JNI callback {function_name_debug} failed to prepare notification: {err:?}"
                );
            }
        }
    } else {
        error!("Java callback failed to get native session from handle");
    }
}

#[async_trait]
impl BackendSession for AndroidSession {
    fn supports_scanning(&self) -> bool {
        true
    }
    fn supports_select_peripheral(&self) -> bool {
        self.companion_enabled
    }
    fn supports_declare_peripheral(&self) -> bool {
        true
    }
    fn has_scan_permission(&self) -> bool {
        self.jvm
            .attach_current_thread(|env| {
                self.jsession
                    .check_bluetooth_scan_permission(env)
                    .catch(env)
            })
            .unwrap_or(false)
    }

    fn has_connect_permission(&self) -> bool {
        self.require_connect().is_ok()
    }

    async fn start_scanning(&self, filter: &Filter) -> Result<()> {
        debug!("BLE: backend: start_scanning");
        self.jvm.attach_current_thread(|jenv| {
            let ble_session = &self.jsession;

            ble_session.scanner_config_reset(jenv).catch(jenv)?;
            for uuid in filter.service_uuids.iter() {
                let uuid_str = uuid.to_string();
                let uuid_jstr = jenv.new_string(uuid_str)?;
                ble_session
                    .scanner_config_add_service_uuid(jenv, &uuid_jstr)
                    .catch(jenv)?;
            }
            let status_code = ble_session.start_scanning(jenv).catch(jenv)?;
            debug!(
                "BLE: backend: start_scanning: jni done with status {}",
                status_code
            );

            if status_code == BleSession::SCAN_STATUS_SUCCESS(jenv)? {
                Ok(())
            } else if status_code == BleSession::SCAN_STATUS_PERMISSION_DENIED(jenv)? {
                Err(Error::PermissionDenied(AndroidPermission::BluetoothScan))
            } else if status_code == BleSession::SCAN_STATUS_LOCATION_DENIED(jenv)? {
                Err(Error::PermissionDenied(AndroidPermission::FineLocation))
            } else if status_code == BleSession::SCAN_STATUS_ALREADY_SCANNING(jenv)? {
                Err(Error::Other(anyhow!("Already scanning")))
            } else if status_code == BleSession::SCAN_STATUS_BLUETOOTH_UNAVAILABLE(jenv)? {
                Err(Error::Other(anyhow!("Bluetooth unavailable")))
            } else {
                Err(Error::Other(anyhow!("Unknown scan status: {status_code}")))
            }
        })
    }

    async fn stop_scanning(&self) -> Result<()> {
        debug!("BLE: backend: stop_scanning");
        self.jvm.attach_current_thread(|jenv| {
            let ble_session = &self.jsession;

            ble_session.stop_scanning(jenv).catch(jenv).map_err(|err| {
                if matches!(err, Error::PeripheralAccessDenied) {
                    Error::PermissionDenied(AndroidPermission::BluetoothScan)
                } else {
                    err
                }
            })?;
            debug!("BLE: backend: stop_scanning: jni done");

            Ok(())
        })
    }

    async fn select_peripheral(&self, filter: &Filter) -> Result<()> {
        self.require_connect()?;
        debug!("BLE: backend: select_peripheral");
        self.jvm.attach_current_thread(|env| {
            let status = self.jsession.select_device(env).catch(env)?;
            if status == BleSession::SELECT_DEVICE_STATUS_SUCCESS(env)? {
                Ok(())
            } else if status == BleSession::SELECT_DEVICE_STATUS_UNSUPPORTED(env)? {
                Err(Error::Unsupported)
            } else if status == BleSession::SELECT_DEVICE_STATUS_ERROR(env)? {
                Err(Error::Other(anyhow!("Error starting device selection")))
            } else {
                Err(Error::Other(anyhow!(
                    "Unknown select device status: {status}"
                )))
            }
        })
    }

    fn declare_peripheral(&self, address: Address, name: String) -> Result<PeripheralHandle> {
        // On Android bluetooth addresses are MAC48 addresses stored as uppercase
        // hex octets separated by colons like: "F0:E1:D2:C3:B4:A5"
        //
        // It looks like we can rely on their format being a stable part of the API
        // (we don't have to treat them as opaque strings) considering that there
        // is also a BluetoothAdapater.checkBluetoothAddress() which also documents that it
        // expects this format, and there is a BluetoothAdapter.getRemoteDevice() API
        // that optionally takes a 6 byte[] array for the address, instead of a
        // String.

        let mac = match address {
            Address::MAC(MAC(mac)) => mac,
            Address::String(address_str) => match try_u64_from_mac48_str(&address_str) {
                Some(mac) => mac,
                None => {
                    return Err(Error::Other(anyhow!(
                        "Unsupported device address format: {}",
                        address_str
                    )))
                }
            },
            _ => {
                return Err(Error::Other(anyhow!(
                    "Unsupported device address format: {:?}",
                    address
                )))
            }
        };

        let peripheral_handle = self.peripheral_from_mac(mac)?;
        let _ = self.backend_bus.send(BackendEvent::PeripheralPropertySet {
            peripheral_handle,
            property: BackendPeripheralProperty::Name(name),
        });
        Ok(peripheral_handle)
    }

    #[named]
    async fn peripheral_connect(&self, peripheral_handle: PeripheralHandle) -> Result<()> {
        trace!(function_name!());

        self.require_connect()?;
        let io_bus_tx = self
            .ensure_peripheral_binding_and_io_task(peripheral_handle)
            .await?;

        //let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestConnect {})?;

        //let status = oneshot_rx.await?;
        //status
        Ok(())
    }

    async fn peripheral_disconnect(&self, peripheral_handle: PeripheralHandle) -> Result<()> {
        // TODO: add a try_peripheral_drop_gatt_state method which returns
        // a Result
        self.peripheral_drop_gatt_state(peripheral_handle);
        Ok(())
    }

    fn peripheral_drop_gatt_state(&self, peripheral_handle: PeripheralHandle) {
        if let Err(err) = self.cancel_peripheral_io_task(peripheral_handle) {
            error!("Failed to cancel IO task for peripheral {peripheral_handle:?}: {err}");
        }

        if let Ok(android_peripheral) = self.android_peripheral_from_handle(peripheral_handle) {
            let peripheral_state = android_peripheral.inner.state.read().unwrap();
            peripheral_state.gatt_services.clear();
            peripheral_state.gatt_characteristics.clear();
            peripheral_state.gatt_descriptors.clear();
        }
    }

    async fn peripheral_read_rssi(&self, peripheral_handle: PeripheralHandle) -> Result<i16> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::ReadRSSI {
            result_tx: oneshot_tx,
        })?;

        self.gatt_response(oneshot_rx).await
    }

    async fn peripheral_discover_gatt_services(
        &self, peripheral_handle: PeripheralHandle, of_interest_hint: Option<Vec<Uuid>>,
    ) -> Result<()> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        //let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestDiscoverServices {})?;

        //oneshot_rx.await?
        Ok(())
    }

    async fn gatt_service_discover_includes(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
    ) -> Result<()> {
        self.require_connect()?;
        debug!("gatt_service_discover_includes");
        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;

        // Android doesn't explicitly expose include / characteristic discovery, since they
        // are also discovered as part of service discovery, so we can simply enumerate
        // the includes and forward them to the frontend...
        //
        // (Since this doesn't directly interact with the GATT server we don't handle this
        //  via the IO task.)

        self.jvm.attach_current_thread::<_, _, Error>(|jenv| {
            let gatt_service =
                self.gatt_service_from_handle(jenv, &android_peripheral, service_handle)?;

            debug!("calling JNI getServiceIncludes()");
            let includes = self
                .jsession
                .get_service_includes(jenv, &gatt_service)
                .catch(jenv)?;
            debug!("enumerating includes...");
            let mut list_iter = includes.iter(jenv)?;
            while let Some(included_service) = list_iter.next(jenv)? {
                let included_service = GattService::cast_local(jenv, included_service)?;
                let included_uuid = self.get_service_uuid(jenv, &included_service)?;
                let included_service_handle = self.get_service_handle(jenv, &included_service)?;
                debug!("notifying include: uuid = {included_uuid}");
                let _ = self.backend_bus.send(BackendEvent::GattIncludedService {
                    peripheral_handle,
                    parent_service_handle: service_handle,
                    included_service_handle,
                    uuid: included_uuid,
                });
            }

            Ok(())
        })?;

        // XXX: For better consistency with other platforms maybe we should
        // queue the completion to be delivered asynchronously?

        let _ = self
            .backend_bus
            .send(BackendEvent::GattIncludedServicesComplete {
                peripheral_handle,
                service_handle,
                error: None,
            });

        Ok(())
    }

    async fn gatt_service_discover_characteristics(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
    ) -> Result<()> {
        self.require_connect()?;
        debug!("gatt_service_discover_characteristics");

        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;
        let peripheral_state = android_peripheral.inner.state.read().unwrap();

        // Android doesn't explicitly expose include / characteristic discovery, since they
        // are also discovered as part of service discovery, so we can simply enumerate
        // the characteristics and forward them to the frontend...
        //
        // (Since this doesn't directly interact with the GATT server we don't handle this
        //  via the IO task.)

        self.jvm.attach_current_thread::<_, _, Error>(|jenv| {
            let gatt_service =
                self.gatt_service_from_handle(jenv, &android_peripheral, service_handle)?;

            debug!("calling JNI getServiceCharacteristics()");
            let characteristics = self
                .jsession
                .get_service_characteristics(jenv, &gatt_service)
                .catch(jenv)?;
            debug!("enumerating characteristics...");
            let mut list_iter = characteristics.iter(jenv)?;
            while let Some(characteristic) = list_iter.next(jenv)? {
                let characteristic = GattCharacteristic::cast_local(jenv, characteristic)?;
                let characteristic_uuid = self.get_characteristic_uuid(jenv, &characteristic)?;
                let characteristic_handle =
                    self.get_characteristic_handle(jenv, &characteristic)?;
                let characteristic_global_ref = jenv.new_global_ref(&characteristic)?;
                peripheral_state
                    .gatt_characteristics
                    .insert(characteristic_handle, characteristic_global_ref);

                let properties = self.get_characteristic_properties(jenv, &characteristic)?;
                debug!("notifying characteristics: uuid = {characteristic_uuid}");
                let _ = self.backend_bus.send(BackendEvent::GattCharacteristic {
                    peripheral_handle,
                    service_handle,
                    characteristic_handle,
                    uuid: characteristic_uuid,
                    properties,
                });
            }

            Ok(())
        })?;

        // XXX: For better consistency with other platforms maybe we should
        // queue the completion to be delivered asynchronously?

        let _ = self
            .backend_bus
            .send(BackendEvent::GattCharacteristicsComplete {
                peripheral_handle,
                service_handle,
                error: None,
            });

        Ok(())
    }

    async fn gatt_characteristic_read(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle, cache_mode: crate::CacheMode,
    ) -> Result<Vec<u8>> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        // Unlike most requests that notify their completion only via events we currently
        // support awaiting on the completion of a GATT characteristic read. We pass
        // a oneshot over to the IO task that will be signaled on completion
        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestReadCharacteristic {
            service_handle,
            characteristic_handle,
            result_tx: oneshot_tx,
        })?;

        self.gatt_response(oneshot_rx).await
    }

    async fn gatt_characteristic_write(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle, write_type: crate::characteristic::WriteType,
        data: &[u8],
    ) -> Result<()> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        //let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestWriteCharacteristic {
            service_handle,
            characteristic_handle,
            value: data.into(),
            write_type,
        })?;

        //let status = oneshot_rx.await?;
        //status
        Ok(())
    }

    async fn gatt_characteristic_subscribe(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
    ) -> Result<()> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;
        io_bus_tx.send(IOCmd::RequestSubscribeCharacteristic {
            characteristic_handle,
        })?;
        Ok(())
    }

    async fn gatt_characteristic_unsubscribe(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
    ) -> Result<()> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;
        io_bus_tx.send(IOCmd::RequestUnsubscribeCharacteristic {
            characteristic_handle,
        })?;
        Ok(())
    }

    async fn gatt_characteristic_discover_descriptors(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle,
    ) -> Result<()> {
        self.require_connect()?;
        let android_peripheral = self.android_peripheral_from_handle(peripheral_handle)?;
        let peripheral_state = android_peripheral.inner.state.read().unwrap();

        // Android doesn't explicitly expose descriptor discovery, since they
        // are also discovered as part of service discovery, so we can simply enumerate
        // the descriptors and forward them to the frontend...
        //
        // (Since this doesn't directly interact with the GATT server we don't handle this
        //  via the IO task.)

        self.jvm.attach_current_thread::<_, _, Error>(|jenv| {
            let ble_device = self.get_ble_device(jenv, &android_peripheral)?;
            let gatt_characteristic = self.gatt_characteristic_from_handle(
                jenv,
                &android_peripheral,
                characteristic_handle,
            )?;

            debug!("calling JNI getCharacteristicDescriptors()");
            let descriptors = self
                .jsession
                .get_characteristic_descriptors(jenv, &gatt_characteristic)
                .catch(jenv)?;

            debug!("enumerating descriptors...");
            let mut list_iter = descriptors.iter(jenv)?;
            while let Some(descriptor) = list_iter.next(jenv)? {
                let descriptor = GattDescriptor::cast_local(jenv, descriptor)?;
                let descriptor_uuid = self.get_descriptor_uuid(jenv, &descriptor)?;
                // This will call through to Java to allocate a new ID for the descriptor that
                // can be passed over JNI
                let descriptor_handle =
                    self.get_descriptor_handle(jenv, &ble_device, &descriptor)?;
                let descriptor_global_ref = jenv.new_global_ref(descriptor)?;
                peripheral_state
                    .gatt_descriptors
                    .insert(descriptor_handle, descriptor_global_ref);
                debug!("notifying descriptors: uuid = {descriptor_uuid}");
                let _ = self.backend_bus.send(BackendEvent::GattDescriptor {
                    peripheral_handle,
                    service_handle,
                    characteristic_handle,
                    descriptor_handle,
                    uuid: descriptor_uuid,
                });
            }

            Ok(())
        })?;

        // XXX: For better consistency with other platforms maybe we should
        // queue the completion to be delivered asynchronously?

        let _ = self
            .backend_bus
            .send(BackendEvent::GattDescriptorsComplete {
                peripheral_handle,
                service_handle,
                characteristic_handle,
                error: None,
            });

        Ok(())
    }

    async fn gatt_descriptor_read(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle, descriptor_handle: DescriptorHandle,
        cache_mode: CacheMode,
    ) -> Result<Vec<u8>> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        // Unlike most requests that notify their completion only via events we currently
        // support awaiting on the completion of a GATT characteristic read. We pass
        // a oneshot over to the IO task that will be signaled on completion
        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestReadDescriptor {
            service_handle,
            characteristic_handle,
            descriptor_handle,
            result_tx: oneshot_tx,
        })?;

        self.gatt_response(oneshot_rx).await
    }

    async fn gatt_descriptor_write(
        &self, peripheral_handle: PeripheralHandle, service_handle: ServiceHandle,
        characteristic_handle: CharacteristicHandle, descriptor_handle: DescriptorHandle,
        data: &[u8],
    ) -> Result<()> {
        let io_bus_tx = self.gatt_request_bus(peripheral_handle)?;

        //let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        io_bus_tx.send(IOCmd::RequestWriteDescriptor {
            service_handle,
            characteristic_handle,
            descriptor_handle,
            value: data.into(),
        })?;

        //oneshot_rx.await?
        Ok(())
    }

    fn flush(&self, id: u32) -> Result<()> {
        error!("TODO: flush");
        Err(Error::Other(anyhow!("TODO: flush")))
    }
}
