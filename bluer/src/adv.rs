//! Bluetooth LE advertising.

use dbus::{
    arg::{PropMap, RefArg, Variant},
    nonblock::Proxy,
};
use dbus_crossroads::{Crossroads, IfaceBuilder, IfaceToken};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    future::Future,
    ops::Deref,
    sync::{Arc, Mutex},
    time::Duration,
};
use strum::{Display, EnumString};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{
    completion::Completion, method_call, read_dict, Adapter, DbusResult, Error, ErrorKind, Result, SessionInner,
    SERVICE_NAME, TIMEOUT,
};

pub(crate) const MANAGER_INTERFACE: &str = "org.bluez.LEAdvertisingManager1";
pub(crate) const ADVERTISEMENT_INTERFACE: &str = "org.bluez.LEAdvertisement1";
pub(crate) const ADVERTISEMENT_PREFIX: &str = publish_path!("advertising/");

/// Confirmed reason that a Bluetooth LE advertisement was removed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AdvertisementRemoval {
    /// The daemon acknowledged `UnregisterAdvertisement`.
    Unregistered,
    /// The daemon called `LEAdvertisement1.Release`.
    ReleasedByDaemon,
}

pub(crate) struct RegisteredAdvertisement {
    advertisement: Advertisement,
    bluez_owner: String,
    release_tx: mpsc::Sender<()>,
}

impl RegisteredAdvertisement {
    fn accept_release(&self, sender: Option<&str>) -> DbusResult<()> {
        if sender != Some(self.bluez_owner.as_str()) {
            return Err(dbus::MethodErr::failed("Release sender is not the registered Bluetooth daemon"));
        }
        let _ = self.release_tx.try_send(());
        Ok(())
    }
}

impl Deref for RegisteredAdvertisement {
    type Target = Advertisement;

    fn deref(&self) -> &Self::Target {
        &self.advertisement
    }
}

/// Determines the type of advertising packet requested.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display, EnumString)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Type {
    /// Broadcast
    #[strum(serialize = "broadcast")]
    Broadcast,
    /// Peripheral
    #[strum(serialize = "peripheral")]
    Peripheral,
}

impl Default for Type {
    fn default() -> Self {
        Self::Peripheral
    }
}

/// Secondary channel for advertisement.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display, EnumString)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum SecondaryChannel {
    /// 1M
    #[strum(serialize = "1M")]
    OneM,
    /// 2M
    #[strum(serialize = "2M")]
    TwoM,
    /// Coded
    #[strum(serialize = "Coded")]
    Coded,
}

impl Default for SecondaryChannel {
    fn default() -> Self {
        Self::OneM
    }
}

/// Advertisement feature.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display, EnumString)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum Feature {
    /// TX power.
    #[strum(serialize = "tx-power")]
    TxPower,
    /// Appearance.
    #[strum(serialize = "appearance")]
    Appearance,
    /// Local name.
    #[strum(serialize = "local-name")]
    LocalName,
}

/// LE advertising platform feature.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display, EnumString)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum PlatformFeature {
    /// Indicates whether platform can
    /// specify TX power on each
    /// advertising instance.
    #[strum(serialize = "CanSetTxPower")]
    CanSetTxPower,
    /// Indicates whether multiple
    /// advertising will be offloaded
    /// to the controller.
    #[strum(serialize = "HardwareOffload")]
    HardwareOffload,
}

/// Advertising-related controller capabilities.
#[derive(Clone, Debug, Default, Eq, PartialEq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct Capabilities {
    /// Maximum advertising data length.
    pub max_advertisement_length: u8,
    /// Maximum advertising scan response length.
    pub max_scan_response_length: u8,
    /// Minimum advertising TX power (dBm).
    pub min_tx_power: i16,
    /// Maximum advertising TX power (dBm).
    pub max_tx_power: i16,
}

impl Capabilities {
    pub(crate) fn from_dict(dict: &HashMap<String, Variant<Box<dyn RefArg + 'static>>>) -> Result<Self> {
        Ok(Self {
            max_advertisement_length: *read_dict(dict, "MaxAdvLen")?,
            max_scan_response_length: *read_dict(dict, "MaxScnRspLen")?,
            min_tx_power: *read_dict(dict, "MinTxPower")?,
            max_tx_power: *read_dict(dict, "MaxTxPower")?,
        })
    }
}

/// Bluetooth LE advertisement data definition.
///
/// Specifies the Advertisement Data to be broadcast and some advertising
/// parameters.  Properties which are not present will not be included in the
/// data.  Required advertisement data types will always be included.
/// All UUIDs are 128-bit versions in the API, and 16 or 32-bit
/// versions of the same UUID will be used in the advertising data as appropriate.
///
/// Use [Adapter::advertise] to register a new advertisement.
#[derive(Clone, Debug, Default, Eq, PartialEq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Advertisement {
    /// Determines the type of advertising packet requested.
    pub advertisement_type: Type,
    /// List of UUIDs to include in the "Service UUID" field of
    /// the Advertising Data.
    pub service_uuids: BTreeSet<Uuid>,
    /// Manufacturer Data fields to include in
    /// the Advertising Data.
    ///
    /// Keys are the Manufacturer ID
    /// to associate with the data.
    pub manufacturer_data: BTreeMap<u16, Vec<u8>>,
    /// Array of UUIDs to include in "Service Solicitation"
    /// Advertisement Data.
    pub solicit_uuids: BTreeSet<Uuid>,
    /// Service Data elements to include.
    ///
    /// The keys are the
    /// UUID to associate with the data.
    pub service_data: BTreeMap<Uuid, Vec<u8>>,
    /// Advertising Type to include in the Advertising
    /// Data.
    ///
    /// Key is the advertising type and value is the
    /// data as byte array.
    ///
    /// Note: Types already handled by other properties shall
    /// not be used.
    pub advertising_data: BTreeMap<u8, Vec<u8>>,
    /// Advertise as general discoverable.
    ///
    /// When present this
    /// will override adapter Discoverable property.
    ///
    /// Note: This property shall not be set when Type is set
    /// to broadcast. Additionally, Types that are official
    /// Bluetooth assigned numbers cannot be used. So for
    /// example the Type value of 0x0a cannot be used because
    /// it is assigned as the TX Power Level Type. But,
    /// currently the Type 0x0c is unassigned and can be used.
    pub discoverable: Option<bool>,
    /// The discoverable timeout in seconds.
    ///
    /// A value of zero
    /// means that the timeout is disabled and it will stay in
    /// discoverable/limited mode forever.
    ///
    /// Note: This property shall not be set when Type is set
    /// to broadcast.
    pub discoverable_timeout: Option<Duration>,
    /// List of system features to be included in the advertising
    /// packet.
    pub system_includes: BTreeSet<Feature>,
    /// Local name to be used in the advertising report.
    ///
    /// If the
    /// string is too big to fit into the packet it will be
    /// truncated.
    pub local_name: Option<String>,
    /// Appearance to be used in the advertising report.
    pub appearance: Option<u16>,
    /// Duration of the advertisement in seconds.
    ///
    /// If there are
    /// other applications advertising no duration is set the
    /// default is 2 seconds.
    pub duration: Option<Duration>,
    /// Timeout of the advertisement in seconds.
    ///
    /// This defines
    /// the lifetime of the advertisement.
    pub timeout: Option<Duration>,
    /// Secondary channel to be used.
    ///
    /// Primary channel is
    /// always set to "1M" except when "Coded" is set.
    pub secondary_channel: Option<SecondaryChannel>,
    /// Minimum advertising interval to be used by the
    /// advertising set, in milliseconds.
    ///
    /// Acceptable values
    /// are in the range [20ms, 10,485s]. If the provided
    /// MinInterval is larger than the provided MaxInterval,
    /// the registration will return failure.
    pub min_interval: Option<Duration>,
    /// Maximum advertising interval to be used by the
    /// advertising set, in milliseconds.
    ///
    /// Acceptable values
    /// are in the range [20ms, 10,485s]. If the provided
    /// MinInterval is larger than the provided MaxInterval,
    /// the registration will return failure.
    pub max_interval: Option<Duration>,
    /// Requested transmission power of this advertising set.
    ///
    /// The provided value is used only if the "CanSetTxPower"
    /// feature is enabled on the Advertising Manager. The
    /// provided value must be in range [-127 to +20], where
    /// units are in dBm.
    pub tx_power: Option<i16>,
    #[doc(hidden)]
    pub _non_exhaustive: (),
}

struct Removal {
    trigger_tx: Mutex<Option<oneshot::Sender<()>>>,
    completion: Completion<AdvertisementRemoval>,
}

impl Removal {
    fn new() -> (Arc<Self>, oneshot::Receiver<()>) {
        let (trigger_tx, trigger_rx) = oneshot::channel();
        (Arc::new(Self { trigger_tx: Mutex::new(Some(trigger_tx)), completion: Completion::new() }), trigger_rx)
    }

    fn trigger(&self) {
        if let Some(trigger_tx) = self.trigger_tx.lock().unwrap().take() {
            let _ = trigger_tx.send(());
        }
    }

    fn complete(&self, result: Result<AdvertisementRemoval>) {
        self.trigger_tx.lock().unwrap().take();
        self.completion.complete(result);
    }

    async fn wait(&self) -> Result<AdvertisementRemoval> {
        self.completion.wait().await
    }
}

fn start_removal<U, UF, R, RF>(
    mut release_rx: mpsc::Receiver<()>, unregister: U, remove_export: R,
) -> Arc<Removal>
where
    U: FnOnce() -> UF + Send + 'static,
    UF: Future<Output = Result<()>> + Send + 'static,
    R: FnOnce() -> RF + Send + 'static,
    RF: Future<Output = ()> + Send + 'static,
{
    let (removal, trigger_rx) = Removal::new();
    let task_removal = removal.clone();
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            Some(()) = release_rx.recv() => Ok(AdvertisementRemoval::ReleasedByDaemon),
            _ = trigger_rx => {
                let unregister = unregister();
                tokio::pin!(unregister);
                tokio::select! {
                    biased;
                    Some(()) = release_rx.recv() => Ok(AdvertisementRemoval::ReleasedByDaemon),
                    result = &mut unregister => match result {
                        Ok(()) => Ok(AdvertisementRemoval::Unregistered),
                        Err(_) if release_rx.try_recv().is_ok() => {
                            Ok(AdvertisementRemoval::ReleasedByDaemon)
                        }
                        Err(error) => Err(error),
                    }
                }
            },
        };
        if result.is_ok() {
            remove_export().await;
        }
        task_removal.complete(result);
    });
    removal
}

fn start_registration<F, U, UF, R, RF>(
    name: dbus::Path<'static>, registration: F, release_rx: mpsc::Receiver<()>, unregister: U, remove_export: R,
) -> oneshot::Receiver<Result<AdvertisementHandle>>
where
    F: Future<Output = Result<()>> + Send + 'static,
    U: FnOnce() -> UF + Send + 'static,
    UF: Future<Output = Result<()>> + Send + 'static,
    R: FnOnce() -> RF + Send + 'static,
    RF: Future<Output = ()> + Send + 'static,
{
    let (ready_tx, ready_rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = match registration.await {
            Ok(()) => {
                let removal = start_removal(release_rx, unregister, remove_export);
                Ok(AdvertisementHandle { name, removal })
            }
            Err(error) => {
                remove_export().await;
                Err(error)
            }
        };
        let _ = ready_tx.send(result);
    });
    ready_rx
}

impl Advertisement {
    pub(crate) fn register_interface(cr: &mut Crossroads) -> IfaceToken<Arc<RegisteredAdvertisement>> {
        cr.register(ADVERTISEMENT_INTERFACE, |ib: &mut IfaceBuilder<Arc<RegisteredAdvertisement>>| {
            ib.method_with_cr_async("Release", (), (), |ctx, cr, ()| {
                let sender = ctx.message().sender().map(|sender| sender.to_string());
                method_call(ctx, cr, move |registered: Arc<RegisteredAdvertisement>| async move {
                    registered.accept_release(sender.as_deref())?;
                    Ok(())
                })
            });

            cr_property!(ib, "Type", la => {
                Some(la.advertisement_type.to_string())
            });
            cr_property!(ib, "ServiceUUIDs", la => {
                Some(la.service_uuids.iter().map(|uuid| uuid.to_string()).collect::<Vec<_>>())
            });
            cr_property!(ib, "ManufacturerData", la => {
                Some(la.manufacturer_data.clone().into_iter().map(|(k, v)| (k, Variant(v))).collect::<HashMap<_, _>>())
            });
            cr_property!(ib, "SolicitUUIDs", la => {
                Some(la.solicit_uuids.iter().map(|uuid| uuid.to_string()).collect::<Vec<_>>())
            });
            cr_property!(ib, "ServiceData", la => {
                Some(la.service_data.iter().map(|(k, v)| (k.to_string(), Variant(v.clone()))).collect::<HashMap<_, _>>())
            });
            cr_property!(ib, "Data", la => {
                Some(la.advertising_data.iter().map(|(k, v)| (*k, Variant(v.clone()))).collect::<HashMap<_, _>>())
            });
            cr_property!(ib, "Discoverable", la => {
                la.discoverable
            });
            cr_property!(ib, "DiscoverableTimeout", la => {
                la.discoverable_timeout.map(|t| t.as_secs().min(u16::MAX as _) as u16)
            });
            cr_property!(ib, "Includes", la => {
                Some(la.system_includes.iter().map(|v| v.to_string()).collect::<Vec<_>>())
            });
            cr_property!(ib, "LocalName", la => {
                la.local_name.clone()
            });
            cr_property!(ib, "Appearance", la => {
                la.appearance
            });
            cr_property!(ib, "Duration", la => {
                la.duration.map(|t| t.as_secs().min(u16::MAX as _) as u16)
            });
            cr_property!(ib, "Timeout", la => {
                la.timeout.map(|t| t.as_secs().min(u16::MAX as _) as u16)
            });
            cr_property!(ib, "SecondaryChannel", la => {
                la.secondary_channel.map(|v| v.to_string())
            });
            cr_property!(ib, "MinInterval", la => {
                la.min_interval.map(|t| t.as_millis().min(u32::MAX as _) as u32)
            });
            cr_property!(ib, "MaxInterval", la => {
                la.max_interval.map(|t| t.as_millis().min(u32::MAX as _) as u32)
            });
            cr_property!(ib, "TxPower", la => {
                la.tx_power
            });
        })
    }

    pub(crate) async fn register(
        self, inner: Arc<SessionInner>, adapter_name: Arc<String>,
    ) -> Result<AdvertisementHandle> {
        let name = dbus::Path::new(format!("{}{}", ADVERTISEMENT_PREFIX, Uuid::new_v4().as_simple())).unwrap();
        let dbus_proxy =
            Proxy::new("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT, inner.connection.clone());
        let (bluez_owner,): (String,) =
            dbus_proxy.method_call("org.freedesktop.DBus", "GetNameOwner", (SERVICE_NAME,)).await?;
        let (release_tx, release_rx) = mpsc::channel(1);
        let registered = Arc::new(RegisteredAdvertisement {
            advertisement: self,
            bluez_owner: bluez_owner.clone(),
            release_tx,
        });
        log::trace!("Publishing advertisement at {}", &name);

        {
            let mut cr = inner.crossroads.lock().await;
            cr.insert(name.clone(), &[inner.le_advertisment_token], registered);
        }

        log::trace!("Registering advertisement at {}", &name);
        let adapter_path = Adapter::dbus_path(&adapter_name)?;
        let registration_proxy =
            Proxy::new(bluez_owner.clone(), adapter_path.clone(), TIMEOUT, inner.connection.clone());
        let unregister_proxy = Proxy::new(bluez_owner, adapter_path, TIMEOUT, inner.connection.clone());
        let unreg_name = name.clone();
        let remove_name = name.clone();
        start_registration(
            name.clone(),
            async move {
                let (): () = registration_proxy
                    .method_call(MANAGER_INTERFACE, "RegisterAdvertisement", (name.clone(), PropMap::new()))
                    .await
                    .map_err(Error::from)?;
                Ok(())
            },
            release_rx,
            move || async move {
                log::trace!("Unregistering advertisement at {}", &unreg_name);
                let (): () = unregister_proxy
                    .method_call(MANAGER_INTERFACE, "UnregisterAdvertisement", (unreg_name,))
                    .await
                    .map_err(Error::from)?;
                Ok(())
            },
            move || async move {
                log::trace!("Unpublishing advertisement at {}", &remove_name);
                let mut cr = inner.crossroads.lock().await;
                let _: Option<Arc<RegisteredAdvertisement>> = cr.remove(&remove_name);
            },
        )
        .await
        .map_err(|_| Error::new(ErrorKind::Failed))?
    }
}

/// Handle to active Bluetooth LE advertisement.
///
/// Drop to unregister advertisement.
#[must_use = "AdvertisementHandle must be held for advertisement to be broadcasted"]
pub struct AdvertisementHandle {
    name: dbus::Path<'static>,
    removal: Arc<Removal>,
}

impl Drop for AdvertisementHandle {
    fn drop(&mut self) {
        self.removal.trigger();
    }
}

impl AdvertisementHandle {
    /// Unregister the advertisement and wait for confirmed removal.
    ///
    /// The operation continues if this future is cancelled. Later calls to
    /// [`unregister`](Self::unregister) or [`wait_removed`](Self::wait_removed)
    /// return the stored result.
    pub async fn unregister(&self) -> Result<AdvertisementRemoval> {
        self.removal.trigger();
        self.removal.wait().await
    }

    /// Wait for confirmed removal without starting unregistration. This method
    /// returns the stored result after removal completes.
    pub async fn wait_removed(&self) -> Result<AdvertisementRemoval> {
        self.removal.wait().await
    }
}

impl fmt::Debug for AdvertisementHandle {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "AdvertisementHandle {{ {} }}", &self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, ErrorKind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::{mpsc, Notify};

    fn path() -> dbus::Path<'static> {
        format!("{ADVERTISEMENT_PREFIX}test").into()
    }

    fn test_handle(
        unregister_result: Result<()>,
    ) -> (AdvertisementHandle, Arc<Removal>, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let exported = Arc::new(AtomicBool::new(true));
        let (_release_tx, release_rx) = mpsc::channel(1);
        let calls_for_task = calls.clone();
        let exported_for_task = exported.clone();
        let removal = start_removal(
            release_rx,
            move || async move {
                calls_for_task.fetch_add(1, Ordering::SeqCst);
                unregister_result
            },
            move || async move {
                exported_for_task.store(false, Ordering::SeqCst);
            },
        );
        (AdvertisementHandle { name: path(), removal: removal.clone() }, removal, calls, exported)
    }

    #[tokio::test]
    async fn explicit_unregister_sends_one_request_and_returns_unregistered() {
        let (handle, _, calls, exported) = test_handle(Ok(()));

        assert_eq!(handle.unregister().await.unwrap(), AdvertisementRemoval::Unregistered);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!exported.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancelled_unregister_can_rejoin_without_second_request() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exported = Arc::new(AtomicBool::new(true));
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let (_release_tx, release_rx) = mpsc::channel(1);
        let calls_for_task = calls.clone();
        let started_for_task = started.clone();
        let finish_for_task = finish.clone();
        let exported_for_task = exported.clone();
        let removal = start_removal(
            release_rx,
            move || async move {
                calls_for_task.fetch_add(1, Ordering::SeqCst);
                started_for_task.notify_one();
                finish_for_task.notified().await;
                Ok(())
            },
            move || async move {
                exported_for_task.store(false, Ordering::SeqCst);
            },
        );
        let handle = AdvertisementHandle { name: path(), removal };

        let mut unregister = Box::pin(handle.unregister());
        tokio::select! {
            _ = &mut unregister => panic!("unregister completed before the injected operation"),
            _ = started.notified() => {}
        }
        drop(unregister);
        finish.notify_one();

        assert_eq!(handle.wait_removed().await.unwrap(), AdvertisementRemoval::Unregistered);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn later_unregister_returns_the_sticky_result() {
        let (handle, _, calls, _) = test_handle(Ok(()));

        assert_eq!(handle.unregister().await.unwrap(), AdvertisementRemoval::Unregistered);
        assert_eq!(handle.unregister().await.unwrap(), AdvertisementRemoval::Unregistered);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn authenticated_release_returns_released_by_daemon() {
        let exported = Arc::new(AtomicBool::new(true));
        let (release_tx, release_rx) = mpsc::channel(1);
        let exported_for_task = exported.clone();
        let removal = start_removal(
            release_rx,
            || async { futures::future::pending::<Result<()>>().await },
            move || async move {
                exported_for_task.store(false, Ordering::SeqCst);
            },
        );
        let registered = RegisteredAdvertisement {
            advertisement: Advertisement::default(),
            bluez_owner: ":1.42".to_owned(),
            release_tx,
        };

        registered.accept_release(Some(":1.42")).unwrap();

        assert_eq!(removal.wait().await.unwrap(), AdvertisementRemoval::ReleasedByDaemon);
        assert!(!exported.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn release_during_unregister_overrides_later_failure() {
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let (release_tx, release_rx) = mpsc::channel(1);
        let started_for_task = started.clone();
        let finish_for_task = finish.clone();
        let removal = start_removal(
            release_rx,
            move || async move {
                started_for_task.notify_one();
                finish_for_task.notified().await;
                Err(Error::new(ErrorKind::Failed))
            },
            || async {},
        );

        removal.trigger();
        started.notified().await;
        release_tx.send(()).await.unwrap();
        finish.notify_one();

        assert_eq!(removal.wait().await.unwrap(), AdvertisementRemoval::ReleasedByDaemon);
    }

    #[tokio::test]
    async fn release_from_another_bus_owner_is_rejected() {
        let (release_tx, mut release_rx) = mpsc::channel(1);
        let registered = RegisteredAdvertisement {
            advertisement: Advertisement::default(),
            bluez_owner: ":1.42".to_owned(),
            release_tx,
        };

        assert!(registered.accept_release(Some(":1.99")).is_err());
        assert!(release_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn registration_failure_removes_the_exported_object() {
        let exported = Arc::new(AtomicBool::new(true));
        let exported_for_cleanup = exported.clone();
        let (_release_tx, release_rx) = mpsc::channel(1);

        let result = start_registration(
            path(),
            async { Err(Error::new(ErrorKind::Failed)) },
            release_rx,
            || async { Ok(()) },
            move || async move {
                exported_for_cleanup.store(false, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();

        assert_eq!(result.unwrap_err().kind, ErrorKind::Failed);
        assert!(!exported.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancelled_registration_unregisters_after_late_success() {
        let calls = Arc::new(AtomicUsize::new(0));
        let exported = Arc::new(AtomicBool::new(true));
        let calls_for_unregister = calls.clone();
        let exported_for_cleanup = exported.clone();
        let (finish_tx, finish_rx) = oneshot::channel();
        let (_release_tx, release_rx) = mpsc::channel(1);
        let registration = start_registration(
            path(),
            async move {
                let _ = finish_rx.await;
                Ok(())
            },
            release_rx,
            move || async move {
                calls_for_unregister.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            move || async move {
                exported_for_cleanup.store(false, Ordering::SeqCst);
            },
        );

        drop(registration);
        let _ = finish_tx.send(());

        tokio::time::timeout(std::time::Duration::from_millis(100), async {
            while exported.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled registration did not clean up");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ambiguous_unregister_retains_export_until_session_close() {
        let (handle, _, calls, exported) = test_handle(Err(Error::new(ErrorKind::Failed)));

        assert_eq!(handle.unregister().await.unwrap_err().kind, ErrorKind::Failed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(exported.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn drop_triggers_one_best_effort_unregister() {
        let (handle, removal, calls, exported) = test_handle(Ok(()));

        drop(handle);

        assert_eq!(removal.wait().await.unwrap(), AdvertisementRemoval::Unregistered);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!exported.load(Ordering::SeqCst));
    }
}
