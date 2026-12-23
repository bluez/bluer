//! Bluetooth session.

pub(crate) mod event;

use dbus::{message::MatchRule, nonblock::SyncConnection};
use dbus_crossroads::{Crossroads, IfaceToken};
use dbus_tokio::connection;
use futures::{
    channel::{mpsc, oneshot},
    lock::Mutex,
    Future, Stream, StreamExt,
};
use std::{
    collections::HashMap,
    fmt::{Debug, Formatter},
    sync::{Arc, Weak},
};
use tokio::task::{spawn_blocking, JoinHandle};

use crate::{
    adapter,
    adv::{Advertisement, RegisteredAdvertisement},
    agent::{Agent, AgentHandle, RegisteredAgent},
    all_dbus_objects, gatt,
    monitor::RegisteredMonitor,
    Adapter, DiscoveryFilter, Error, ErrorKind, Result,
};

use self::event::SubscriptionReq;
pub(crate) use self::event::{Event, EventReceiver};

#[cfg(feature = "mesh")]
use crate::mesh::{
    agent::RegisteredProvisionAgent, application::RegisteredApplication, element::RegisteredElement,
    network::Network, provisioner::RegisteredProvisioner,
};

#[cfg(feature = "rfcomm")]
use crate::rfcomm::{profile::RegisteredProfile, Profile, ProfileHandle};

/// Terminate TX and terminated RX for single session.
type SingleSessionTerm = (Weak<oneshot::Sender<()>>, oneshot::Receiver<()>);

/// Shared state of all objects in a Bluetooth session.
pub(crate) struct SessionInner {
    pub connection: Arc<SyncConnection>,
    pub crossroads: Mutex<Crossroads>,
    pub le_advertisment_token: IfaceToken<Arc<RegisteredAdvertisement>>,
    pub gatt_reg_service_token: IfaceToken<Arc<gatt::local::RegisteredService>>,
    pub gatt_reg_characteristic_token: IfaceToken<Arc<gatt::local::RegisteredCharacteristic>>,
    pub gatt_reg_characteristic_descriptor_token: IfaceToken<Arc<gatt::local::RegisteredDescriptor>>,
    pub gatt_profile_token: IfaceToken<gatt::local::Profile>,
    pub agent_token: IfaceToken<Arc<RegisteredAgent>>,
    #[cfg(feature = "mesh")]
    pub application_token: IfaceToken<Arc<RegisteredApplication>>,
    #[cfg(feature = "mesh")]
    pub element_token: IfaceToken<Arc<RegisteredElement>>,
    #[cfg(feature = "mesh")]
    pub provisioner_token: IfaceToken<Arc<RegisteredApplication>>,
    #[cfg(feature = "mesh")]
    pub provision_agent_token: IfaceToken<Arc<RegisteredProvisionAgent>>,
    pub monitor_token: IfaceToken<Arc<RegisteredMonitor>>,
    #[cfg(feature = "rfcomm")]
    pub profile_token: IfaceToken<Arc<RegisteredProfile>>,
    pub single_sessions: Mutex<HashMap<dbus::Path<'static>, SingleSessionTerm>>,
    pub event_sub_tx: mpsc::Sender<SubscriptionReq>,
    dbus_task: JoinHandle<connection::IOResourceError>,
    pub adapter_discovery_filter: Mutex<HashMap<String, DiscoveryFilter>>,
    pub adapter_discovery_state: Mutex<HashMap<String, Arc<adapter::DiscoveryState>>>,
}

impl SessionInner {
    pub async fn single_session(
        &self, path: &dbus::Path<'static>, start_fn: impl Future<Output = Result<()>>,
        stop_fn: impl Future<Output = ()> + Send + 'static,
    ) -> Result<SingleSessionToken> {
        let mut single_sessions = self.single_sessions.lock().await;

        if let Some((term_tx_weak, termed_rx)) = single_sessions.get_mut(path) {
            match term_tx_weak.upgrade() {
                Some(term_tx) => {
                    log::trace!("Using existing single session for {}", &path);
                    return Ok(SingleSessionToken(term_tx));
                }
                None => {
                    log::trace!("Waiting for termination of previous single session for {}", &path);
                    let _ = termed_rx.await;
                    single_sessions.remove(path);
                }
            }
        }

        log::trace!("Starting new single session for {}", &path);
        start_fn.await?;

        let (term_tx, term_rx) = oneshot::channel();
        let term_tx = Arc::new(term_tx);
        let (termed_tx, termed_rx) = oneshot::channel();
        single_sessions.insert(path.clone(), (Arc::downgrade(&term_tx), termed_rx));

        let path = path.clone();
        tokio::spawn(async move {
            let _ = term_rx.await;
            log::trace!("Terminating single session for {}", &path);
            stop_fn.await;
            let _ = termed_tx.send(());
            log::trace!("Terminated single session for {}", &path);
        });

        Ok(SingleSessionToken(term_tx))
    }

    pub(crate) async fn events(&self, path: dbus::Path<'static>, child_objects: bool) -> Result<EventReceiver> {
        Event::subscribe(&mut self.event_sub_tx.clone(), path, child_objects).await
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        // documentation for dbus_tokio::connection::IOResource indicates it is abortable
        self.dbus_task.abort();
    }
}

#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct SingleSessionToken(Arc<oneshot::Sender<()>>);

impl Drop for SingleSessionToken {
    fn drop(&mut self) {
        // required for drop order
    }
}

/// Bluetooth session.
///
/// Encapsulates a connection to the system Bluetooth daemon.
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Clone)]
pub struct Session {
    inner: Arc<SessionInner>,
}

/// Limits for retained Bluetooth session events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct EventLimits {
    /// Maximum active event subscriptions.
    pub max_subscriptions: usize,
    /// Maximum retained raw D-Bus events.
    pub raw_event_count: usize,
    /// Maximum retained raw D-Bus event bytes.
    pub raw_event_bytes: usize,
    /// Maximum marshalled bytes for one D-Bus event.
    pub max_event_bytes: usize,
    /// Maximum retained events in each subscription.
    pub subscriber_event_count: usize,
    /// Maximum retained event bytes in each subscription.
    pub subscriber_event_bytes: usize,
}

impl EventLimits {
    /// Create event retention limits.
    pub const fn new(
        max_subscriptions: usize, raw_event_count: usize, raw_event_bytes: usize, max_event_bytes: usize,
        subscriber_event_count: usize, subscriber_event_bytes: usize,
    ) -> Self {
        Self {
            max_subscriptions,
            raw_event_count,
            raw_event_bytes,
            max_event_bytes,
            subscriber_event_count,
            subscriber_event_bytes,
        }
    }
}

/// Bluetooth session configuration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct SessionConfig {
    /// Optional event retention limits. The default event dispatcher is unbounded.
    pub event_limits: Option<EventLimits>,
}

impl SessionConfig {
    /// Set event retention limits.
    pub const fn with_event_limits(mut self, event_limits: EventLimits) -> Self {
        self.event_limits = Some(event_limits);
        self
    }
}

impl Debug for Session {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        write!(f, "Session {{ {} }}", self.inner.connection.unique_name())
    }
}

pub(crate) struct LegacyStream<S> {
    inner: S,
    done: bool,
}

impl<S> Unpin for LegacyStream<S> where S: Unpin {}

impl<S, T> Stream for LegacyStream<S>
where
    S: Stream<Item = Result<T>> + Unpin,
{
    type Item = T;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.done {
            return std::task::Poll::Ready(None);
        }
        match std::pin::Pin::new(&mut self.inner).poll_next(cx) {
            std::task::Poll::Ready(Some(Ok(item))) => std::task::Poll::Ready(Some(item)),
            std::task::Poll::Ready(Some(Err(_))) | std::task::Poll::Ready(None) => {
                self.done = true;
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

pub(crate) fn legacy_stream<S, T>(stream: S) -> LegacyStream<S>
where
    S: Stream<Item = Result<T>> + Unpin,
{
    LegacyStream { inner: stream, done: false }
}

/// Bluetooth session event.
#[cfg_attr(docsrs, doc(cfg(feature = "bluetoothd")))]
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SessionEvent {
    /// Adapter added.
    AdapterAdded(String),
    /// Adapter removed.
    AdapterRemoved(String),
}

fn map_session_events(events: EventReceiver) -> futures::stream::BoxStream<'static, Result<SessionEvent>> {
    events
        .filter_map(|event| {
            futures::future::ready(match event {
                Ok(Event::ObjectAdded { object, interfaces })
                    if interfaces.iter().any(|interface| interface == adapter::INTERFACE) =>
                {
                    Adapter::parse_dbus_path(&object).map(|name| Ok(SessionEvent::AdapterAdded(name.to_owned())))
                }
                Ok(Event::ObjectRemoved { object, interfaces })
                    if interfaces.iter().any(|interface| interface == adapter::INTERFACE) =>
                {
                    Adapter::parse_dbus_path(&object)
                        .map(|name| Ok(SessionEvent::AdapterRemoved(name.to_owned())))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
        })
        .boxed()
}

impl Session {
    /// Create a new Bluetooth session.
    ///
    /// This establishes a connection to the system Bluetooth daemon over D-Bus.
    pub async fn new() -> Result<Self> {
        Self::new_with_config(SessionConfig::default()).await
    }

    /// Create a new Bluetooth session with the specified configuration.
    ///
    /// This establishes a connection to the system Bluetooth daemon over D-Bus.
    pub async fn new_with_config(config: SessionConfig) -> Result<Self> {
        if let Some(limits) = config.event_limits {
            event::validate_limits(limits)?;
        }
        let (resource, connection) = spawn_blocking(connection::new_system_sync).await??;
        let dbus_task = tokio::spawn(resource);
        log::trace!("Connected to D-Bus with unique name {}", &connection.unique_name());

        let mut crossroads = Crossroads::new();
        crossroads.set_async_support(Some((
            connection.clone(),
            Box::new(|x| {
                tokio::spawn(x);
            }),
        )));

        crossroads.set_object_manager_support(Some(connection.clone()));

        let le_advertisment_token = Advertisement::register_interface(&mut crossroads);
        let gatt_service_token = gatt::local::RegisteredService::register_interface(&mut crossroads);
        let gatt_reg_characteristic_token =
            gatt::local::RegisteredCharacteristic::register_interface(&mut crossroads);
        let gatt_reg_characteristic_descriptor_token =
            gatt::local::RegisteredDescriptor::register_interface(&mut crossroads);
        let gatt_profile_token = gatt::local::Profile::register_interface(&mut crossroads);
        let agent_token = RegisteredAgent::register_interface(&mut crossroads);
        let monitor_token = RegisteredMonitor::register_interface(&mut crossroads);
        #[cfg(feature = "rfcomm")]
        let profile_token = RegisteredProfile::register_interface(&mut crossroads);
        #[cfg(feature = "mesh")]
        let application_token = RegisteredApplication::register_interface(&mut crossroads);
        #[cfg(feature = "mesh")]
        let element_token = RegisteredElement::register_interface(&mut crossroads);
        #[cfg(feature = "mesh")]
        let provisioner_token = RegisteredProvisioner::register_interface(&mut crossroads);
        #[cfg(feature = "mesh")]
        let provision_agent_token = RegisteredProvisionAgent::register_interface(&mut crossroads);

        let (event_sub_tx, event_sub_rx) = mpsc::channel(1);
        Event::handle_connection(connection.clone(), event_sub_rx, config.event_limits).await?;

        let inner = Arc::new(SessionInner {
            connection: connection.clone(),
            crossroads: Mutex::new(crossroads),
            le_advertisment_token,
            gatt_reg_service_token: gatt_service_token,
            gatt_reg_characteristic_token,
            gatt_reg_characteristic_descriptor_token,
            gatt_profile_token,
            agent_token,
            #[cfg(feature = "mesh")]
            application_token,
            #[cfg(feature = "mesh")]
            element_token,
            #[cfg(feature = "mesh")]
            provisioner_token,
            #[cfg(feature = "mesh")]
            provision_agent_token,
            monitor_token,
            #[cfg(feature = "rfcomm")]
            profile_token,
            single_sessions: Mutex::new(HashMap::new()),
            event_sub_tx,
            dbus_task,
            adapter_discovery_filter: Mutex::new(HashMap::new()),
            adapter_discovery_state: Mutex::new(HashMap::new()),
        });

        let mc_callback = connection.add_match(MatchRule::new_method_call()).await?;
        let mc_inner = Arc::downgrade(&inner);
        tokio::spawn(async move {
            let (_mc_callback, mut mc_stream) = mc_callback.msg_stream();
            while let Some(msg) = mc_stream.next().await {
                let mc_inner = match mc_inner.upgrade() {
                    Some(inner) => inner,
                    None => return,
                };
                let mut crossroads = mc_inner.crossroads.lock().await;
                let _ = crossroads.handle_message(msg, &*mc_inner.connection);
            }
        });

        Ok(Self { inner })
    }

    /// Create an interface to the default Bluetooth adapter.
    ///
    /// If `hci0` is present it is used as the default adapter.
    /// Otherwise the adapter that is first by lexicographic sorting is used as default.
    ///
    /// If the system has no Bluetooth adapter an error with
    /// [ErrorKind::NotFound] is returned.
    pub async fn default_adapter(&self) -> Result<Adapter> {
        let mut names = self.adapter_names().await?;
        if names.iter().any(|name| name == adapter::DEFAULT_NAME) {
            self.adapter(adapter::DEFAULT_NAME)
        } else {
            names.sort();
            match names.first() {
                Some(name) => self.adapter(name),
                None => Err(Error::new(ErrorKind::NotFound)),
            }
        }
    }

    /// Enumerate connected Bluetooth adapters and return their names.
    pub async fn adapter_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for (path, interfaces) in all_dbus_objects(&self.inner.connection).await? {
            match Adapter::parse_dbus_path(&path) {
                Some(name) if interfaces.contains_key(adapter::INTERFACE) => {
                    names.push(name.to_string());
                }
                _ => (),
            }
        }
        Ok(names)
    }

    /// Create an interface to the Bluetooth adapter with the specified name.
    pub fn adapter(&self, adapter_name: &str) -> Result<Adapter> {
        Adapter::new(self.inner.clone(), adapter_name)
    }

    /// Create an interface for the Bluetooth mesh network.
    #[cfg(feature = "mesh")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mesh")))]
    pub async fn mesh(&self) -> Result<Network> {
        Network::new(self.inner.clone()).await
    }

    /// Registers a Bluetooth authorization agent handler.
    ///
    /// Every application can register its own agent to use
    /// that agent for all actions triggered by that application.
    ///
    /// It is not required by an application to register
    /// an agent. If an application chooses not to
    /// register an agent, the default agent is used. This
    /// is in most cases a good idea. Only applications
    /// like a pairing wizard should register their own
    /// agent.
    ///
    /// An application can only register one agent. Multiple
    /// agents per application are not supported.
    ///
    /// Drop the returned [AgentHandle] to unregister the agent.
    pub async fn register_agent(&self, agent: Agent) -> Result<AgentHandle> {
        let reg_agent = RegisteredAgent::new(agent);
        reg_agent.register(self.inner.clone()).await
    }

    /// This registers a [Bluetooth profile implementation](Profile) for RFCOMM connections.
    ///
    /// The returned [ProfileHandle] provides a stream of
    /// [connection requests](crate::rfcomm::ConnectRequest).
    ///
    /// Drop the handle to unregister the profile.
    #[cfg(feature = "rfcomm")]
    #[cfg_attr(docsrs, doc(cfg(feature = "rfcomm")))]
    pub async fn register_profile(&self, profile: Profile) -> Result<ProfileHandle> {
        let (req_tx, req_rx) = tokio::sync::mpsc::channel(1);
        let reg_profile = RegisteredProfile::new(req_tx);
        reg_profile.register(self.inner.clone(), profile, req_rx).await
    }

    /// Stream adapter added and removed events.
    pub async fn events(&self) -> Result<impl Stream<Item = SessionEvent>> {
        let events = self.events_fallible().await?;
        Ok(legacy_stream(events))
    }

    /// Stream adapter added and removed events, including terminal event errors.
    pub async fn events_fallible(&self) -> Result<impl Stream<Item = Result<SessionEvent>>> {
        let obj_events = self.inner.events(adapter::PATH.into(), true).await?;
        Ok(map_session_events(obj_events))
    }
}

#[cfg(test)]
mod fallible_events_tests {
    use super::*;
    use futures::StreamExt;
    use std::collections::HashSet;

    fn adapter_event(name: &str, added: bool) -> Event {
        let object = format!("/org/bluez/{name}").into();
        let interfaces = HashSet::from([adapter::INTERFACE.to_owned()]);
        if added {
            Event::ObjectAdded { object, interfaces }
        } else {
            Event::ObjectRemoved { object, interfaces }
        }
    }

    #[tokio::test]
    async fn session_fallible_events_return_ordered_overflow() {
        let receiver = event::test_receiver(
            2,
            vec![adapter_event("hci0", true), adapter_event("hci0", false), adapter_event("hci1", true)],
        );
        let mut events = map_session_events(receiver);

        assert_eq!(events.next().await.unwrap().unwrap(), SessionEvent::AdapterAdded("hci0".to_owned()));
        assert_eq!(events.next().await.unwrap().unwrap(), SessionEvent::AdapterRemoved("hci0".to_owned()));
        assert_eq!(events.next().await.unwrap().unwrap_err().kind, ErrorKind::EventQueueOverflow);
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn legacy_event_stream_ends_at_overflow() {
        let receiver = event::test_receiver(1, vec![adapter_event("hci0", true), adapter_event("hci0", false)]);
        let mut events = legacy_stream(map_session_events(receiver));

        assert_eq!(events.next().await.unwrap(), SessionEvent::AdapterAdded("hci0".to_owned()));
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn legacy_stream_cannot_bypass_bounded_session_limits() {
        let receiver = event::test_receiver(0, vec![adapter_event("hci0", true)]);
        let mut events = legacy_stream(map_session_events(receiver));

        assert!(events.next().await.is_none());
    }
}
