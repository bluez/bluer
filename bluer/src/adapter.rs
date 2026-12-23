//! Bluetooth adapter.

use dbus::{
    arg::{PropMap, RefArg, Variant},
    nonblock::{Proxy, SyncConnection},
    Path,
};
#[cfg(test)]
use futures::future::BoxFuture;
use futures::{
    future,
    stream::{self, SelectAll},
    Stream, StreamExt,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::{Debug, Formatter},
    pin::Pin,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    task::{Context, Poll},
};
use strum::{Display, EnumString};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::{
    adv,
    adv::{Advertisement, AdvertisementHandle, Capabilities, Feature, PlatformFeature, SecondaryChannel},
    all_dbus_objects,
    completion::Completion,
    device,
    device::Device,
    gatt, legacy_stream,
    monitor::MonitorManager,
    Address, AddressType, Error, ErrorKind, Event, EventReceiver, InternalErrorKind, Modalias, Result,
    SessionInner, SERVICE_NAME, TIMEOUT,
};

pub(crate) const INTERFACE: &str = "org.bluez.Adapter1";
pub(crate) const PATH: &str = "/org/bluez";
pub(crate) const PREFIX: &str = "/org/bluez/";

/// Default adapter name.
pub(crate) const DEFAULT_NAME: &str = "hci0";

/// Result of releasing one managed discovery lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DiscoveryRelease {
    /// Other discovery leases remain active.
    LeaseReleased,
    /// The final lease stopped discovery.
    DiscoveryStopped,
}

enum StopDiscovery {
    BlueZ {
        dbus_path: Path<'static>,
        connection: Arc<SyncConnection>,
    },
    #[cfg(test)]
    Test(Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>),
}

impl StopDiscovery {
    async fn call(&self) -> Result<()> {
        match self {
            Self::BlueZ { dbus_path, connection } => {
                log::trace!("{}: {}.StopDiscovery ()", dbus_path, SERVICE_NAME);
                let proxy = Proxy::new(SERVICE_NAME, dbus_path.clone(), TIMEOUT, connection.clone());
                let result = proxy.method_call(INTERFACE, "StopDiscovery", ()).await.map_err(Error::from);
                log::trace!("{}: {}.StopDiscovery () -> {:?}", dbus_path, SERVICE_NAME, &result);
                result
            }
            #[cfg(test)]
            Self::Test(stop) => stop().await,
        }
    }
}

#[derive(Default)]
struct DiscoveryStateInner {
    leases: HashSet<u64>,
    next_lease: u64,
    poisoned: Option<Error>,
}

pub(crate) struct DiscoveryState {
    inner: tokio::sync::Mutex<DiscoveryStateInner>,
    daemon_state: AtomicU8,
    stop: StopDiscovery,
}

const DISCOVERY_STOPPED: u8 = 0;
const DISCOVERY_ACTIVE: u8 = 1;
const DISCOVERY_STOPPING: u8 = 2;

impl DiscoveryState {
    fn new(stop: StopDiscovery) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(DiscoveryStateInner::default()),
            daemon_state: AtomicU8::new(DISCOVERY_STOPPED),
            stop,
        }
    }

    async fn acquire<F>(self: &Arc<Self>, start: F) -> Result<DiscoveryLease>
    where
        F: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (ready_tx, ready_rx) = oneshot::channel();
        let state = self.clone();
        tokio::spawn(async move {
            let result = state.acquire_inner(start).await;
            let _ = ready_tx.send(result);
        });
        ready_rx.await.map_err(|_| Error::new(ErrorKind::Failed))?
    }

    async fn acquire_inner<F>(self: &Arc<Self>, start: F) -> Result<DiscoveryLease>
    where
        F: std::future::Future<Output = Result<()>>,
    {
        let mut inner = self.inner.lock().await;
        if let Some(error) = &inner.poisoned {
            return Err(error.clone());
        }
        let id = inner.next_lease;
        let next_lease = id.checked_add(1).ok_or_else(|| Error::new(ErrorKind::Failed))?;
        if self.daemon_state.load(Ordering::Acquire) == DISCOVERY_STOPPED {
            start.await?;
            self.daemon_state.store(DISCOVERY_ACTIVE, Ordering::Release);
        }
        inner.next_lease = next_lease;
        inner.leases.insert(id);
        let completion = Arc::new(Completion::new());
        let (release_tx, release_rx) = oneshot::channel();
        let state = self.clone();
        let task_completion = completion.clone();
        tokio::spawn(async move {
            let _ = release_rx.await;
            state.release_lease(id, task_completion).await;
        });
        Ok(DiscoveryLease { id, release_tx: Some(release_tx), completion })
    }

    async fn release_lease(&self, id: u64, completion: Arc<Completion<DiscoveryRelease>>) {
        let mut inner = self.inner.lock().await;
        if !inner.leases.remove(&id) {
            return;
        }
        if !inner.leases.is_empty() {
            drop(inner);
            completion.complete(Ok(DiscoveryRelease::LeaseReleased));
            return;
        }

        if self.daemon_state.load(Ordering::Acquire) == DISCOVERY_STOPPED {
            drop(inner);
            completion.complete(Ok(DiscoveryRelease::DiscoveryStopped));
            return;
        }
        self.daemon_state.store(DISCOVERY_STOPPING, Ordering::Release);
        match self.stop.call().await {
            Ok(()) => {
                self.daemon_state.store(DISCOVERY_STOPPED, Ordering::Release);
                drop(inner);
                completion.complete(Ok(DiscoveryRelease::DiscoveryStopped));
            }
            Err(_) if self.daemon_state.load(Ordering::Acquire) == DISCOVERY_STOPPED => {
                drop(inner);
                completion.complete(Ok(DiscoveryRelease::DiscoveryStopped));
            }
            Err(error) => {
                inner.poisoned = Some(error.clone());
                drop(inner);
                completion.complete(Err(error));
            }
        }
    }

    async fn is_active(&self) -> bool {
        let inner = self.inner.lock().await;
        inner.poisoned.is_some() || self.daemon_state.load(Ordering::Acquire) != DISCOVERY_STOPPED
    }

    fn mark_stopped(&self) {
        self.daemon_state.store(DISCOVERY_STOPPED, Ordering::Release);
    }
}

struct DiscoveryLease {
    id: u64,
    release_tx: Option<oneshot::Sender<()>>,
    completion: Arc<Completion<DiscoveryRelease>>,
}

impl Debug for DiscoveryLease {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DiscoveryLease").field("id", &self.id).finish_non_exhaustive()
    }
}

impl DiscoveryLease {
    fn request_release(&mut self) {
        if let Some(release_tx) = self.release_tx.take() {
            let _ = release_tx.send(());
        }
    }

    async fn release(&mut self) -> Result<DiscoveryRelease> {
        self.request_release();
        self.completion.wait().await
    }
}

impl Drop for DiscoveryLease {
    fn drop(&mut self) {
        self.request_release();
    }
}

/// Fallible device discovery stream with explicit release.
pub struct ManagedDiscovery {
    events: futures::stream::BoxStream<'static, Result<AdapterEvent>>,
    lease: DiscoveryLease,
}

impl Unpin for ManagedDiscovery {}

impl Stream for ManagedDiscovery {
    type Item = Result<AdapterEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().events.as_mut().poll_next(cx)
    }
}

impl ManagedDiscovery {
    /// End this event stream, release its discovery lease, and wait for any required final stop.
    ///
    /// The release continues if this future is cancelled. A later call returns
    /// the stored result. If the final stop fails, later managed discovery
    /// attempts on this session return the same error.
    pub async fn release(&mut self) -> Result<DiscoveryRelease> {
        self.events = stream::empty().boxed();
        self.lease.release().await
    }
}

fn map_adapter_events(
    name: Arc<String>, events: EventReceiver,
) -> futures::stream::BoxStream<'static, Result<AdapterEvent>> {
    events
        .flat_map(move |event| match event {
            Ok(Event::ObjectAdded { object, .. }) => match Device::parse_dbus_path(&object) {
                Some((adapter, address)) if adapter == *name => {
                    stream::once(async move { Ok(AdapterEvent::DeviceAdded(address)) }).boxed()
                }
                _ => stream::empty().boxed(),
            },
            Ok(Event::ObjectRemoved { object, .. }) => match Device::parse_dbus_path(&object) {
                Some((adapter, address)) if adapter == *name => {
                    stream::once(async move { Ok(AdapterEvent::DeviceRemoved(address)) }).boxed()
                }
                _ => stream::empty().boxed(),
            },
            Ok(Event::PropertiesChanged { changed, .. }) => stream::iter(
                AdapterProperty::from_prop_map(changed)
                    .into_iter()
                    .map(|property| Ok(AdapterEvent::PropertyChanged(property))),
            )
            .boxed(),
            Err(error) => stream::once(async move { Err(error) }).boxed(),
        })
        .boxed()
}

fn discovery_events<S>(
    known: Vec<Address>, events: S, state: Arc<DiscoveryState>,
) -> futures::stream::BoxStream<'static, Result<AdapterEvent>>
where
    S: Stream<Item = Result<AdapterEvent>> + Send + 'static,
{
    let change_events = events.take_while(move |event| {
        let active = !matches!(event, Ok(AdapterEvent::PropertyChanged(AdapterProperty::Discovering(false))));
        if !active {
            state.mark_stopped();
        }
        future::ready(active)
    });
    let known_events = stream::iter(known).map(|address| Ok(AdapterEvent::DeviceAdded(address)));
    known_events.chain(change_events).boxed()
}

/// Interface to a Bluetooth adapter.
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Clone)]
pub struct Adapter {
    inner: Arc<SessionInner>,
    dbus_path: Path<'static>,
    name: Arc<String>,
}

impl Debug for Adapter {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        f.debug_struct("Adapter").field("name", &self.name()).finish()
    }
}

impl Adapter {
    /// Create Bluetooth adapter interface for adapter with specified name.
    pub(crate) fn new(inner: Arc<SessionInner>, name: &str) -> Result<Self> {
        Ok(Self {
            inner,
            dbus_path: Path::new(PREFIX.to_string() + name)
                .map_err(|_| Error::new(ErrorKind::InvalidName(name.to_string())))?,
            name: Arc::new(name.to_string()),
        })
    }

    fn proxy(&self) -> Proxy<'_, &SyncConnection> {
        Proxy::new(SERVICE_NAME, &self.dbus_path, TIMEOUT, &*self.inner.connection)
    }

    pub(crate) fn dbus_path(adapter_name: &str) -> Result<Path<'static>> {
        Path::new(format!("{PREFIX}{adapter_name}",))
            .map_err(|_| Error::new(ErrorKind::InvalidName((*adapter_name).to_string())))
    }

    pub(crate) fn parse_dbus_path_prefix<'a>(path: &'a Path) -> Option<(&'a str, &'a str)> {
        match path.strip_prefix(PREFIX) {
            Some(p) => {
                let sep = p.find('/').unwrap_or(p.len());
                Some((&p[0..sep], &p[sep..]))
            }
            None => None,
        }
    }

    pub(crate) fn parse_dbus_path<'a>(path: &'a Path) -> Option<&'a str> {
        match Self::parse_dbus_path_prefix(path) {
            Some((v, "")) => Some(v),
            _ => None,
        }
    }

    /// The Bluetooth adapter name.
    ///
    /// For example `hci0`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Bluetooth addresses of discovered Bluetooth devices.
    pub async fn device_addresses(&self) -> Result<Vec<Address>> {
        let mut addrs = Vec::new();
        for (path, interfaces) in all_dbus_objects(&self.inner.connection).await? {
            match Device::parse_dbus_path(&path) {
                Some((adapter, addr)) if adapter == *self.name && interfaces.contains_key(device::INTERFACE) => {
                    addrs.push(addr)
                }
                _ => (),
            }
        }
        Ok(addrs)
    }

    /// Starts monitoring of advertisements.
    ///
    /// Once a monitoring job is activated by BlueZ, the client can expect to get
    /// notified on the targeted advertisements no matter if there is an ongoing
    /// discovery session.
    ///
    /// Use the returned [`MonitorManager`] to target advertisements
    /// and drop it to stop monitoring advertisements.
    pub async fn monitor(&self) -> Result<MonitorManager> {
        MonitorManager::new(self.inner.clone(), self.name()).await
    }

    /// Get interface to Bluetooth device of specified address.
    pub fn device(&self, address: Address) -> Result<Device> {
        Device::new(self.inner.clone(), self.name.clone(), address)
    }

    /// Gets the filter used for device discovery.
    pub async fn discovery_filter(&self) -> DiscoveryFilter {
        self.inner.adapter_discovery_filter.lock().await.get(self.name()).cloned().unwrap_or_default()
    }

    /// Sets the filter used for device discovery.
    ///
    /// Setting a discovery filter does not guarantee that all its filters will be applied.
    /// A discovery session from another program might be active, leading to merging of
    /// the discovery filters by the Bluetooth daemon.
    ///
    /// The discovery filter can only be changed when no device discovery is currently active.
    /// Otherwise a [DiscoveryActive error](ErrorKind::DiscoveryActive) will be returned.
    pub async fn set_discovery_filter(&self, discovery_filter: DiscoveryFilter) -> Result<()> {
        let state = self.inner.adapter_discovery_state.lock().await.get(self.name()).cloned();
        if let Some(state) = state {
            if state.is_active().await {
                return Err(Error::new(ErrorKind::DiscoveryActive));
            }
        }

        self.inner.adapter_discovery_filter.lock().await.insert(self.name().to_string(), discovery_filter);
        Ok(())
    }

    /// This method starts the device discovery session.
    ///
    /// This includes an inquiry procedure and remote device name resolving.
    ///
    /// This process will start streaming device addresses as new devices are discovered.
    /// A device may be discovered multiple times.
    ///
    /// All already known devices are also included in the device stream.
    /// This may include devices that are currently not in range.
    /// Check the [Device::rssi] property to see if the device is currently present.
    ///
    /// Device properties are queried asynchronously and may not be available
    /// yet when a [DeviceAdded event](AdapterEvent::DeviceAdded) occurs.
    /// Use [discover_devices_with_changes](Self::discover_devices_with_changes)
    /// when you want to be notified when the device properties change.
    ///
    /// The discovery filter can be configured using [set_discovery_filter](Self::set_discovery_filter).
    pub async fn discover_devices(&self) -> Result<impl Stream<Item = AdapterEvent>> {
        let discovery = self.discover_devices_managed().await?;
        Ok(legacy_stream(discovery))
    }

    /// Start device discovery with fallible events and explicit release.
    pub async fn discover_devices_managed(&self) -> Result<ManagedDiscovery> {
        let events = self.events_fallible().await?;
        let known = self.device_addresses().await?;
        let stop =
            StopDiscovery::BlueZ { dbus_path: self.dbus_path.clone(), connection: self.inner.connection.clone() };
        let state = {
            let mut states = self.inner.adapter_discovery_state.lock().await;
            states.entry(self.name().to_owned()).or_insert_with(|| Arc::new(DiscoveryState::new(stop))).clone()
        };
        let adapter = self.clone();
        let lease = state
            .acquire(async move {
                let (): () = adapter
                    .call_method("SetDiscoveryFilter", (adapter.discovery_filter().await.into_dict(),))
                    .await?;
                let (): () = adapter.call_method("StartDiscovery", ()).await?;
                Ok(())
            })
            .await?;
        Ok(ManagedDiscovery { events: discovery_events(known, events, state), lease })
    }

    /// This method starts the device discovery session and notifies of device property changes.
    ///
    /// This includes an inquiry procedure and remote device name resolving.
    ///
    /// This process will start streaming device addresses as new devices are discovered.
    /// Each time device properties change you will receive an additional
    /// [DeviceAdded event](AdapterEvent::DeviceAdded) for that device.
    ///
    /// All already known devices are also included in the device stream.
    /// This may include devices that are currently not in range.
    /// Check the [Device::rssi] property to see if the device is currently present.
    ///
    /// The discovery filter can be configured using [set_discovery_filter](Self::set_discovery_filter).
    pub async fn discover_devices_with_changes(&self) -> Result<impl Stream<Item = AdapterEvent>> {
        let (tx, rx) = mpsc::channel(1);
        let mut discovery = self.discover_devices().await?;
        let adapter = self.clone();

        tokio::spawn(async move {
            let mut changes = SelectAll::new();

            loop {
                tokio::select! {
                    evt = discovery.next() => {
                        match evt {
                            Some(AdapterEvent::DeviceAdded(addr)) => {
                                if let Ok(dev) = adapter.device(addr) {
                                    if let Ok(dev_evts) = dev.events().await {
                                        changes.push(dev_evts.map(move |_| addr));
                                    }
                                }
                                let _ = tx.send(AdapterEvent::DeviceAdded(addr)).await;
                            },
                            Some(AdapterEvent::DeviceRemoved(addr)) => {
                                let _ = tx.send(AdapterEvent::DeviceRemoved(addr)).await;
                            },
                            Some(_) => (),
                            None => break,
                        }
                    },
                    Some(addr) = changes.next(), if !changes.is_empty() => {
                        let _ = tx.send(AdapterEvent::DeviceAdded(addr)).await;
                    },
                    () = tx.closed() => break,
                }
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    dbus_interface!();
    dbus_default_interface!(INTERFACE);

    /// Streams adapter property and device changes.
    ///
    /// The stream ends when the adapter is removed.
    pub async fn events(&self) -> Result<impl Stream<Item = AdapterEvent>> {
        let events = self.events_fallible().await?;
        Ok(legacy_stream(events))
    }

    /// Streams adapter property and device changes, including terminal event errors.
    ///
    /// The stream ends when the adapter is removed.
    pub async fn events_fallible(&self) -> Result<impl Stream<Item = Result<AdapterEvent>>> {
        let events = self.inner.events(self.dbus_path.clone(), true).await?;
        Ok(map_adapter_events(self.name.clone(), events))
    }

    /// Registers an advertisement object to be sent over the LE
    /// Advertising channel.
    ///
    /// InvalidArguments error indicates that the object has
    /// invalid or conflicting properties.
    ///
    /// InvalidLength error indicates that the data
    /// provided generates a data packet which is too long.
    ///
    /// The properties of this object are parsed when it is
    /// registered, and any changes are ignored.
    ///
    /// If the same object is registered twice it will result in
    /// an AlreadyExists error.
    ///
    /// If the maximum number of advertisement instances is
    /// reached it will result in NotPermitted error.
    ///
    /// Drop the returned [AdvertisementHandle] to unregister the advertisement.
    pub async fn advertise(&self, le_advertisement: Advertisement) -> Result<AdvertisementHandle> {
        le_advertisement.register(self.inner.clone(), self.name.clone()).await
    }

    /// Registers a local GATT services hierarchy (GATT Server).
    ///
    /// Registering a service allows applications to publish a *local* GATT service,
    /// which then becomes available to remote devices.
    ///
    /// Drop the returned [ApplicationHandle](gatt::local::ApplicationHandle) to unregister the application.
    pub async fn serve_gatt_application(
        &self, gatt_application: gatt::local::Application,
    ) -> Result<gatt::local::ApplicationHandle> {
        gatt_application.register(self.inner.clone(), self.name.clone()).await
    }

    /// Registers local GATT profiles (GATT Client).
    ///
    /// By registering this type of object
    /// an application effectively indicates support for a specific GATT profile
    /// and requests automatic connections to be established to devices
    /// supporting it.
    ///
    /// Drop the returned [ProfileHandle](gatt::local::ProfileHandle) to unregister the application.
    pub async fn register_gatt_profile(
        &self, gatt_profile: gatt::local::Profile,
    ) -> Result<gatt::local::ProfileHandle> {
        gatt_profile.register(self.inner.clone(), self.name.clone()).await
    }

    // ===========================================================================================
    // Methods
    // ===========================================================================================

    /// This removes the remote device object for the given
    /// device address.
    ///
    /// It will remove also the pairing information.
    pub async fn remove_device(&self, address: Address) -> Result<()> {
        let path = Device::dbus_path(self.name(), address)?;
        let () = self.call_method("RemoveDevice", ((path),)).await?;
        Ok(())
    }

    /// This method connects to device without need of
    /// performing General Discovery.
    ///
    /// Connection mechanism is
    /// similar to Connect method from Device1 interface with
    /// exception that this method returns success when physical
    /// connection is established. After this method returns,
    /// services discovery will continue and any supported
    /// profile will be connected. There is no need for calling
    /// Connect on Device1 after this call. If connection was
    /// successful this method returns the created
    /// device object.
    ///
    /// Parameters are the following:
    ///
    /// * `address` -
    ///   The Bluetooth device address of the remote
    ///   device.
    /// * `address_type` -
    ///   The Bluetooth device Address Type. This is
    ///   address type that should be used for initial
    ///   connection.
    ///
    /// This method is experimental.
    pub async fn connect_device(&self, address: Address, address_type: AddressType) -> Result<Device> {
        let mut m = PropMap::new();
        m.insert("Address".to_string(), Variant(address.to_string().box_clone()));
        match address_type {
            AddressType::LePublic | AddressType::LeRandom => {
                m.insert("AddressType".to_string(), Variant(address_type.to_string().box_clone()));
            }
            AddressType::BrEdr => (),
        }
        let (_path,): (Path,) = self.call_method("ConnectDevice", (m,)).await?;

        self.device(address)
    }
}

define_properties!(
    Adapter,
    /// Bluetooth adapter property.
    pub AdapterProperty => {

        // ===========================================================================================
        // Adapter properties
        // ===========================================================================================

        /// The Bluetooth adapter address.
        property(
            Address, Address,
            dbus: (INTERFACE, "Address", String, MANDATORY),
            get: (address, v => { v.parse()? }),
        );

        /// The Bluetooth adapter address type.
        ///
        /// For dual-mode and BR/EDR
        /// only adapter this defaults to "public". Single mode LE
        /// adapters may have either value. With privacy enabled
        /// this contains type of Identity Address and not type of
        /// address used for connection.
        property(
            AddressType, AddressType,
            dbus: (INTERFACE, "AddressType", String, MANDATORY),
            get: (address_type, v => {v.parse()?}),
        );

        ///	The Bluetooth system name (pretty hostname).
        ///
        /// This property is either a static system default
        /// or controlled by an external daemon providing
        /// access to the pretty hostname configuration.
        property(
            SystemName, String,
            dbus: (INTERFACE, "Name", String, MANDATORY),
            get: (system_name, v => {v.to_owned()}),
        );

        /// The Bluetooth friendly name.
        ///
        /// This value can be changed.
        ///
        /// In case no alias is set, it will return the system
        /// provided name. Setting an empty string as alias will
        /// convert it back to the system provided name.
        ///
        /// When resetting the alias with an empty string, the
        /// property will default back to system name.
        ///
        /// On a well configured system, this property never
        /// needs to be changed since it defaults to the system
        /// name and provides the pretty hostname. Only if the
        /// local name needs to be different from the pretty
        /// hostname, this property should be used as last
        /// resort.
        property(
            Alias, String,
            dbus: (INTERFACE, "Alias", String, MANDATORY),
            get: (alias, v => {v.to_owned()}),
            set: (set_alias, v => {v}),
        );

        /// The Bluetooth class of device.
        ///
        ///	This property represents the value that is either
        ///	automatically configured by DMI/ACPI information
        ///	or provided as static configuration.
        property(
            Class, u32,
            dbus: (INTERFACE, "Class", u32, MANDATORY),
            get: (class, v => {v.to_owned()}),
        );

        /// Switch an adapter on or off. This will also set the
        /// appropriate connectable state of the controller.
        ///
        /// The value of this property is not persistent. After
        /// restart or unplugging of the adapter it will reset
        /// back to false.
        property(
            Powered, bool,
            dbus: (INTERFACE, "Powered", bool, MANDATORY),
            get: (is_powered, v => {v.to_owned()}),
            set: (set_powered, v => {v}),
        );

        /// Switch an adapter to discoverable or non-discoverable
        /// to either make it visible or hide it.
        ///
        /// This is a global
        /// setting and should only be used by the settings
        /// application.
        ///
        /// If the DiscoverableTimeout is set to a non-zero
        /// value then the system will set this value back to
        /// false after the timer expired.
        ///
        /// In case the adapter is switched off, setting this
        /// value will fail.
        ///
        /// When changing the Powered property the new state of
        /// this property will be updated via a PropertiesChanged
        /// signal.
        ///
        /// For any new adapter this settings defaults to false.
        ///
        /// To send Bluetooth LE advertisements use the
        /// [advertise](Adapter::advertise) method instead.
        property(
            Discoverable, bool,
            dbus: (INTERFACE, "Discoverable", bool, MANDATORY),
            get: (is_discoverable, v => {v.to_owned()}),
            set: (set_discoverable, v => {v}),
        );

        /// Switch an adapter to pairable or non-pairable.
        ///
        /// This is
        /// a global setting and should only be used by the
        /// settings application.
        ///
        /// Note that this property only affects incoming pairing
        /// requests.
        ///
        /// For any new adapter this settings defaults to true.
        property(
            Pairable, bool,
            dbus: (INTERFACE, "Pairable", bool, MANDATORY),
            get: (is_pairable, v => {v.to_owned()}),
            set: (set_pairable, v => {v}),
        );

        /// The pairable timeout in seconds.
        ///
        /// A value of zero
        /// means that the timeout is disabled and it will stay in
        /// pairable mode forever.
        ///
        /// The default value for pairable timeout should be
        /// disabled (value 0).
        property(
            PairableTimeout, u32,
            dbus: (INTERFACE, "PairableTimeout", u32, MANDATORY),
            get: (pairable_timeout, v => {v.to_owned()}),
            set: (set_pairable_timeout, v => {v}),
        );

        /// The discoverable timeout in seconds.
        ///
        /// A value of zero
        /// means that the timeout is disabled and it will stay in
        /// discoverable/limited mode forever.
        ///
        /// The default value for the discoverable timeout should
        /// be 180 seconds (3 minutes).
        property(
            DiscoverableTimeout, u32,
            dbus: (INTERFACE, "DiscoverableTimeout", u32, MANDATORY),
            get: (discoverable_timeout, v => {v.to_owned()}),
            set: (set_discoverable_timeout, v => {v}),
        );

        ///	Indicates that a device discovery procedure is active.
        property(
            Discovering, bool,
            dbus: (INTERFACE, "Discovering", bool, MANDATORY),
            get: (is_discovering, v => {v.to_owned()}),
        );

        /// List of 128-bit UUIDs that represents the available
        /// local services.
        property(
            Uuids, HashSet<Uuid>,
            dbus: (INTERFACE, "UUIDs", Vec<String>, OPTIONAL),
            get: (uuids, v => {
                v
                .iter()
                .map(|uuid| {
                    uuid.parse()
                        .map_err(|_| Error::new(ErrorKind::Internal(InternalErrorKind::InvalidUuid(uuid.to_string()))))
                })
                .collect::<Result<HashSet<Uuid>>>()?
            }),
        );

        /// Local Device ID information in modalias format
        /// used by the kernel and udev.
        property(
            Modalias, Modalias,
            dbus: (INTERFACE, "Modalias", String, OPTIONAL),
            get: (modalias, v => { v.parse()? }),
        );

        // ===========================================================================================
        // LE advertising manager properties
        // ===========================================================================================

        ///	Number of active advertising instances.
        property(
            ActiveAdvertisingInstances, u8,
            dbus: (adv::MANAGER_INTERFACE, "ActiveInstances", u8, MANDATORY),
            get: (active_advertising_instances, v => {v.to_owned()}),
        );

        ///	Number of available advertising instances.
        property(
            SupportedAdvertisingInstances, u8,
            dbus: (adv::MANAGER_INTERFACE, "SupportedInstances", u8, MANDATORY),
            get: (supported_advertising_instances, v => {v.to_owned()}),
        );

        /// List of supported system includes.
        property(
            SupportedAdvertisingSystemIncludes, BTreeSet<Feature>,
            dbus: (adv::MANAGER_INTERFACE, "SupportedIncludes", Vec<String>, MANDATORY),
            get: (supported_advertising_system_includes, v => {
                v.iter().filter_map(|s| s.parse().ok()).collect()
            }),
        );

        /// List of supported Secondary channels.
        ///
        /// Secondary
        /// channels can be used to advertise with the
        /// corresponding PHY.
        property(
            SupportedAdvertisingSecondaryChannels, BTreeSet<SecondaryChannel>,
            dbus: (adv::MANAGER_INTERFACE, "SupportedSecondaryChannels", Vec<String>, OPTIONAL),
            get: (supported_advertising_secondary_channels, v => {
                v.iter().filter_map(|s| s.parse().ok()).collect()
            }),
        );

        /// Enumerates Advertising-related controller capabilities
        /// useful to the client.
        property(
            SupportedAdvertisingCapabilities, Capabilities,
            dbus: (adv::MANAGER_INTERFACE, "SupportedCapabilities", HashMap<String, Variant<Box<dyn RefArg  + 'static>>>, OPTIONAL),
            get: (supported_advertising_capabilities, v => {
                Capabilities::from_dict(v)?
            }),
        );

        /// List of supported platform features.
        ///
        /// If no features
        /// are available on the platform, the SupportedFeatures
        /// array will be empty.
        property(
            SupportedAdvertisingFeatures, BTreeSet<PlatformFeature>,
            dbus: (adv::MANAGER_INTERFACE, "SupportedFeatures", Vec<String>, OPTIONAL),
            get: (supported_advertising_features, v => {
                v.iter().filter_map(|s| s.parse().ok()).collect()
            }),
        );
    }
);

/// Bluetooth adapter event.
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AdapterEvent {
    /// Bluetooth device with specified address was added.
    DeviceAdded(Address),
    /// Bluetooth device with specified address was removed.
    DeviceRemoved(Address),
    /// Bluetooth adapter property changed.
    PropertyChanged(AdapterProperty),
}

/// Transport parameter determines the type of scan.
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Debug, Clone, Copy, Eq, PartialEq, Display, EnumString)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum DiscoveryTransport {
    /// interleaved scan
    #[strum(serialize = "auto")]
    Auto,
    /// BR/EDR inquiry
    #[strum(serialize = "bredr")]
    BrEdr,
    /// LE scan only
    #[strum(serialize = "le")]
    Le,
}

#[cfg(test)]
mod fallible_events_tests {
    use super::*;
    use crate::session::event::test_receiver;

    fn device_event(address: &str, added: bool) -> Event {
        let object = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_")).into();
        if added {
            Event::ObjectAdded { object, interfaces: HashSet::new() }
        } else {
            Event::ObjectRemoved { object, interfaces: HashSet::new() }
        }
    }

    #[tokio::test]
    async fn adapter_fallible_events_return_ordered_overflow() {
        let first: Address = "00:11:22:33:44:55".parse().unwrap();
        let second: Address = "66:77:88:99:AA:BB".parse().unwrap();
        let receiver = test_receiver(
            2,
            vec![
                device_event("00:11:22:33:44:55", true),
                device_event("66:77:88:99:AA:BB", false),
                device_event("CC:DD:EE:FF:00:11", true),
            ],
        );
        let mut events = map_adapter_events(Arc::new("hci0".to_owned()), receiver);

        assert!(
            matches!(events.next().await.unwrap().unwrap(), AdapterEvent::DeviceAdded(address) if address == first)
        );
        assert!(
            matches!(events.next().await.unwrap().unwrap(), AdapterEvent::DeviceRemoved(address) if address == second)
        );
        assert_eq!(events.next().await.unwrap().unwrap_err().kind, ErrorKind::EventQueueOverflow);
        assert!(events.next().await.is_none());
    }
}

impl Default for DiscoveryTransport {
    fn default() -> Self {
        Self::Auto
    }
}

/// Bluetooth device discovery filter.
///
/// The default discovery filter does not restrict any devices and provides
/// [duplicate data](Self::duplicate_data).
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Default, Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DiscoveryFilter {
    ///  Filter by service UUIDs, empty means match
    ///  _any_ UUID.
    ///
    ///  When a remote device is found that advertises
    ///  any UUID from UUIDs, it will be reported if:
    ///  - pathloss and RSSI are both empty.
    ///  - only pathloss param is set, device advertise
    ///    TX power, and computed pathloss is less than
    ///    pathloss param.
    ///  - only RSSI param is set, and received RSSI is
    ///    higher than RSSI param.
    pub uuids: HashSet<Uuid>,
    /// RSSI threshold value.
    ///
    /// PropertiesChanged signals will be emitted
    /// for already existing Device objects, with
    /// updated RSSI value. If one or more discovery
    /// filters have been set, the RSSI delta-threshold,
    /// that is imposed by StartDiscovery by default,
    /// will not be applied.
    pub rssi: Option<i16>,
    /// Pathloss threshold value.
    ///
    /// PropertiesChanged signals will be emitted
    /// for already existing Device objects, with
    /// updated Pathloss value.
    ///
    /// Must not be set when [`rssi`](Self::rssi) is set.
    pub pathloss: Option<u16>,
    /// Transport parameter determines the type of
    /// scan.
    ///
    /// Possible values:
    ///     "auto"  - interleaved scan
    ///     "bredr" - BR/EDR inquiry
    ///     "le"    - LE scan only
    ///
    /// If "le" or "bredr" Transport is requested,
    /// and the controller doesn't support it,
    /// org.bluez.Error.Failed error will be returned.
    ///
    /// If "auto" transport is requested, scan will use
    /// LE, BREDR, or both, depending on what's
    /// currently enabled on the controller.
    pub transport: DiscoveryTransport,
    /// Disables duplicate detection of advertisement data.
    ///
    /// When enabled PropertiesChanged signals will be
    /// generated for either ManufacturerData and
    /// ServiceData every time they are discovered.
    pub duplicate_data: bool,
    /// Make adapter discoverable while discovering.
    ///
    /// If the adapter is already discoverable setting
    /// this filter won't do anything.
    pub discoverable: bool,
    /// Discover devices where the pattern matches
    /// either the prefix of the address or
    /// device name which is convenient way to limited
    /// the number of device objects created during a
    /// discovery.
    ///
    /// When set disregards device discoverable flags.
    ///
    /// Note: The pattern matching is ignored if there
    /// are other client that don't set any pattern as
    /// it work as a logical OR, also setting empty
    /// string "" pattern will match any device found.
    pub pattern: Option<String>,
    #[doc(hidden)]
    #[cfg_attr(feature = "serde", serde(skip))]
    pub _non_exhaustive: (),
}

impl DiscoveryFilter {
    fn into_dict(self) -> HashMap<&'static str, Variant<Box<dyn RefArg>>> {
        let mut hm: HashMap<&'static str, Variant<Box<dyn RefArg>>> = HashMap::new();
        let Self { uuids, rssi, pathloss, transport, duplicate_data, discoverable, pattern, _non_exhaustive } =
            self;
        hm.insert("UUIDs", Variant(Box::new(uuids.into_iter().map(|uuid| uuid.to_string()).collect::<Vec<_>>())));
        if let Some(rssi) = rssi {
            hm.insert("RSSI", Variant(Box::new(rssi)));
        }
        if let Some(pathloss) = pathloss {
            hm.insert("Pathloss", Variant(Box::new(pathloss)));
        }
        hm.insert("Transport", Variant(Box::new(transport.to_string())));

        // WORKAROUND: bluetoothd has a bug that causes it to crash when deserializing a bool
        //             from D-Bus on some architectures (at least 32-bit ARM). We can partly
        //             work around this by omitting the bools from the dictionary, if they match
        //             the default values.
        if duplicate_data {
            hm.insert("DuplicateData", Variant(Box::new(true)));
        }
        if discoverable {
            hm.insert("Discoverable", Variant(Box::new(true)));
        }

        if let Some(pattern) = pattern {
            hm.insert("Pattern", Variant(Box::new(pattern)));
        }
        hm
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use crate::session::event::test_receiver;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn state_with_stop(result: Result<()>, calls: Arc<AtomicUsize>) -> Arc<DiscoveryState> {
        let stop = StopDiscovery::Test(Arc::new(move || {
            let result = result.clone();
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                result
            })
        }));
        Arc::new(DiscoveryState::new(stop))
    }

    async fn lease(state: &Arc<DiscoveryState>, starts: Arc<AtomicUsize>) -> DiscoveryLease {
        state
            .acquire(async move {
                starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cancelled_acquire_still_stops_completed_discovery() {
        let stops = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops.clone());
        let started = Arc::new(Notify::new());
        let (finish_tx, finish_rx) = oneshot::channel();
        let task_state = state.clone();
        let task_started = started.clone();
        let task = tokio::spawn(async move {
            task_state
                .acquire(async move {
                    task_started.notify_one();
                    let _ = finish_rx.await;
                    Ok(())
                })
                .await
        });

        started.notified().await;
        task.abort();
        let _ = finish_tx.send(());

        tokio::time::timeout(std::time::Duration::from_millis(100), async {
            while stops.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled acquisition did not clean up");
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn daemon_stop_signal_avoids_redundant_stop_and_allows_restart() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops.clone());
        let mut first = lease(&state, starts.clone()).await;

        let stopped = stream::iter([Ok(AdapterEvent::PropertyChanged(AdapterProperty::Discovering(false)))]);
        let mut events = discovery_events(Vec::new(), stopped, state.clone());
        assert!(events.next().await.is_none());

        assert_eq!(first.release().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        let mut second = lease(&state, starts.clone()).await;
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(second.release().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn nonfinal_release_does_not_stop_discovery() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops.clone());
        let mut first = lease(&state, starts.clone()).await;
        let mut second = lease(&state, starts.clone()).await;

        assert_eq!(first.release().await.unwrap(), DiscoveryRelease::LeaseReleased);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(second.release().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
    }

    #[tokio::test]
    async fn serialized_final_release_sends_one_stop_request() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops.clone());
        let mut first = lease(&state, starts.clone()).await;
        let mut second = lease(&state, starts).await;

        let (first_result, second_result) = tokio::join!(first.release(), second.release());
        let results = [first_result.unwrap(), second_result.unwrap()];

        assert!(results.contains(&DiscoveryRelease::LeaseReleased));
        assert!(results.contains(&DiscoveryRelease::DiscoveryStopped));
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_final_release_can_rejoin_without_second_request() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let stops_for_task = stops.clone();
        let started_for_task = started.clone();
        let finish_for_task = finish.clone();
        let stop = StopDiscovery::Test(Arc::new(move || {
            let stops = stops_for_task.clone();
            let started = started_for_task.clone();
            let finish = finish_for_task.clone();
            Box::pin(async move {
                stops.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                finish.notified().await;
                Ok(())
            })
        }));
        let state = Arc::new(DiscoveryState::new(stop));
        let mut lease = lease(&state, starts).await;

        let mut release = Box::pin(lease.release());
        tokio::select! {
            _ = &mut release => panic!("release completed before the injected stop"),
            _ = started.notified() => {}
        }
        drop(release);
        finish.notify_one();

        assert_eq!(lease.release().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn drop_requests_best_effort_release_once() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops.clone());
        let lease = lease(&state, starts).await;
        let completion = lease.completion.clone();

        drop(lease);

        assert_eq!(completion.wait().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_final_stop_poisons_adapter_discovery_state() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Err(Error::new(ErrorKind::Failed)), stops.clone());
        let mut first = lease(&state, starts.clone()).await;

        assert_eq!(first.release().await.unwrap_err().kind, ErrorKind::Failed);
        let next_starts = starts.clone();
        let next = state
            .acquire(async move {
                next_starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await;

        assert_eq!(next.unwrap_err().kind, ErrorKind::Failed);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn released_managed_discovery_ends_its_event_stream() {
        let stops = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let state = state_with_stop(Ok(()), stops);
        let mut discovery = ManagedDiscovery {
            events: stream::pending::<Result<AdapterEvent>>().boxed(),
            lease: lease(&state, starts).await,
        };

        assert_eq!(discovery.release().await.unwrap(), DiscoveryRelease::DiscoveryStopped);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(10), discovery.next())
            .await
            .unwrap()
            .is_none());
    }

    fn device_event(address: &str) -> Event {
        Event::ObjectAdded {
            object: format!("/org/bluez/hci0/dev_{}", address.replace(':', "_")).into(),
            interfaces: HashSet::new(),
        }
    }

    #[tokio::test]
    async fn managed_discovery_returns_events_then_ordered_overflow() {
        let known: Address = "00:11:22:33:44:55".parse().unwrap();
        let discovered: Address = "66:77:88:99:AA:BB".parse().unwrap();
        let receiver =
            test_receiver(1, vec![device_event("66:77:88:99:AA:BB"), device_event("CC:DD:EE:FF:00:11")]);
        let mapped = map_adapter_events(Arc::new("hci0".to_owned()), receiver);
        let state = state_with_stop(Ok(()), Arc::new(AtomicUsize::new(0)));
        let mut events = discovery_events(vec![known], mapped, state);

        assert!(
            matches!(events.next().await.unwrap().unwrap(), AdapterEvent::DeviceAdded(address) if address == known)
        );
        assert!(
            matches!(events.next().await.unwrap().unwrap(), AdapterEvent::DeviceAdded(address) if address == discovered)
        );
        assert_eq!(events.next().await.unwrap().unwrap_err().kind, ErrorKind::EventQueueOverflow);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn legacy_discovery_ends_at_overflow() {
        let discovered: Address = "66:77:88:99:AA:BB".parse().unwrap();
        let receiver =
            test_receiver(1, vec![device_event("66:77:88:99:AA:BB"), device_event("CC:DD:EE:FF:00:11")]);
        let mapped = map_adapter_events(Arc::new("hci0".to_owned()), receiver);
        let state = state_with_stop(Ok(()), Arc::new(AtomicUsize::new(0)));
        let mut events = legacy_stream(discovery_events(Vec::new(), mapped, state));

        assert!(
            matches!(events.next().await.unwrap(), AdapterEvent::DeviceAdded(address) if address == discovered)
        );
        assert!(events.next().await.is_none());
    }
}
