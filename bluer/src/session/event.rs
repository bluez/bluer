use super::EventLimits;
use crate::{parent_path, Error, ErrorKind, InternalErrorKind, Result, SERVICE_NAME};
use dbus::{
    arg::Variant,
    message::SignalArgs,
    nonblock::{
        stdintf::org_freedesktop_dbus::{
            ObjectManagerInterfacesAdded, ObjectManagerInterfacesRemoved, PropertiesPropertiesChanged,
        },
        SyncConnection,
    },
    strings::BusName,
    Message,
};
use futures::{
    channel::{mpsc, oneshot},
    SinkExt, Stream, StreamExt,
};
use lazy_static::lazy_static;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::select;

/// A D-Bus object or property event.
#[derive(Debug)]
pub(crate) enum Event {
    /// Object or object interfaces added.
    ObjectAdded { object: dbus::Path<'static>, interfaces: HashSet<String> },
    /// Object or object interfaces removed.
    ObjectRemoved { object: dbus::Path<'static>, interfaces: HashSet<String> },
    /// Properties changed.
    PropertiesChanged { object: dbus::Path<'static>, interface: String, changed: dbus::arg::PropMap },
}

impl Clone for Event {
    fn clone(&self) -> Self {
        match self {
            Self::ObjectAdded { object, interfaces } => {
                Self::ObjectAdded { object: object.clone(), interfaces: interfaces.clone() }
            }
            Self::ObjectRemoved { object, interfaces } => {
                Self::ObjectRemoved { object: object.clone(), interfaces: interfaces.clone() }
            }
            Self::PropertiesChanged { object, interface, changed } => Self::PropertiesChanged {
                object: object.clone(),
                interface: interface.clone(),
                changed: changed.iter().map(|(key, value)| (key.clone(), Variant(value.0.box_clone()))).collect(),
            },
        }
    }
}

#[derive(Clone, Copy)]
struct QueueLimits {
    count: usize,
    bytes: usize,
    max_item_bytes: usize,
}

#[derive(Default)]
struct QueueState {
    count: usize,
    bytes: usize,
    terminated: bool,
}

struct QueueShared {
    state: Mutex<QueueState>,
    limits: QueueLimits,
}

struct Charge {
    shared: Arc<QueueShared>,
    bytes: usize,
    armed: bool,
}

impl Charge {
    fn release_locked(&mut self, state: &mut QueueState) {
        if self.armed {
            state.count -= 1;
            state.bytes -= self.bytes;
            self.armed = false;
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.armed {
            let shared = self.shared.clone();
            let mut state = shared.state.lock().unwrap();
            self.release_locked(&mut state);
        }
    }
}

struct Retained<T> {
    value: T,
    bytes: usize,
    charge: Option<Charge>,
}

enum QueueItem<T> {
    Value(Retained<T>),
    Terminal(Error),
}

enum QueueTx<T> {
    Bounded(tokio::sync::mpsc::Sender<QueueItem<T>>),
    Unbounded(tokio::sync::mpsc::UnboundedSender<QueueItem<T>>),
}

impl<T> Clone for QueueTx<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Bounded(tx) => Self::Bounded(tx.clone()),
            Self::Unbounded(tx) => Self::Unbounded(tx.clone()),
        }
    }
}

impl<T> QueueTx<T> {
    fn is_closed(&self) -> bool {
        match self {
            Self::Bounded(tx) => tx.is_closed(),
            Self::Unbounded(tx) => tx.is_closed(),
        }
    }

    fn try_send(&self, item: QueueItem<T>) -> std::result::Result<(), QueueItem<T>> {
        match self {
            Self::Bounded(tx) => tx.try_send(item).map_err(|error| error.into_inner()),
            Self::Unbounded(tx) => tx.send(item).map_err(|error| error.0),
        }
    }
}

enum QueueRx<T> {
    Bounded(tokio::sync::mpsc::Receiver<QueueItem<T>>),
    Unbounded(tokio::sync::mpsc::UnboundedReceiver<QueueItem<T>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SendOutcome {
    Accepted,
    Closed,
    Overflow,
    Terminated,
}

struct QueueSender<T> {
    tx: QueueTx<T>,
    shared: Option<Arc<QueueShared>>,
}

impl<T> Clone for QueueSender<T> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), shared: self.shared.clone() }
    }
}

impl<T> QueueSender<T> {
    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    #[cfg(test)]
    fn usage(&self) -> (usize, usize) {
        let state = self.shared.as_ref().unwrap().state.lock().unwrap();
        (state.count, state.bytes)
    }

    fn try_send(&self, value: T, bytes: usize) -> SendOutcome {
        let Some(shared) = &self.shared else {
            let item = QueueItem::Value(Retained { value, bytes: 0, charge: None });
            return match self.tx.try_send(item) {
                Ok(()) => SendOutcome::Accepted,
                Err(_) => SendOutcome::Closed,
            };
        };

        let mut state = shared.state.lock().unwrap();
        if state.terminated {
            return SendOutcome::Terminated;
        }
        if self.tx.is_closed() {
            return SendOutcome::Closed;
        }

        let limits = shared.limits;
        let count_overflow = state.count >= limits.count;
        let byte_overflow = bytes > limits.max_item_bytes
            || state.bytes.checked_add(bytes).map_or(true, |sum| sum > limits.bytes);
        if count_overflow || byte_overflow {
            state.terminated = true;
            let _ = self.tx.try_send(QueueItem::Terminal(Error::new(ErrorKind::EventQueueOverflow)));
            return SendOutcome::Overflow;
        }

        state.count += 1;
        state.bytes += bytes;
        let charge = Charge { shared: shared.clone(), bytes, armed: true };
        let item = QueueItem::Value(Retained { value, bytes, charge: Some(charge) });
        match self.tx.try_send(item) {
            Ok(()) => SendOutcome::Accepted,
            Err(QueueItem::Value(mut retained)) => {
                retained.charge.as_mut().unwrap().release_locked(&mut state);
                if self.tx.is_closed() {
                    SendOutcome::Closed
                } else {
                    state.terminated = true;
                    let _ = self.tx.try_send(QueueItem::Terminal(Error::new(ErrorKind::EventQueueOverflow)));
                    SendOutcome::Overflow
                }
            }
            Err(QueueItem::Terminal(_)) => unreachable!(),
        }
    }

    fn terminate(&self, error: Error) {
        let Some(shared) = &self.shared else {
            return;
        };
        let mut state = shared.state.lock().unwrap();
        if !state.terminated {
            state.terminated = true;
            let _ = self.tx.try_send(QueueItem::Terminal(error));
        }
    }
}

struct QueueReceiver<T> {
    rx: QueueRx<T>,
    terminal_seen: bool,
}

impl<T> Unpin for QueueReceiver<T> {}

impl<T> Stream for QueueReceiver<T> {
    type Item = Result<(T, usize)>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.terminal_seen {
            return Poll::Ready(None);
        }

        let item = match &mut this.rx {
            QueueRx::Bounded(rx) => Pin::new(rx).poll_recv(cx),
            QueueRx::Unbounded(rx) => Pin::new(rx).poll_recv(cx),
        };
        match item {
            Poll::Ready(Some(QueueItem::Value(retained))) => {
                let Retained { value, bytes, charge } = retained;
                drop(charge);
                Poll::Ready(Some(Ok((value, bytes))))
            }
            Poll::Ready(Some(QueueItem::Terminal(error))) => {
                this.terminal_seen = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn bounded_queue<T>(
    count: usize, bytes: usize, max_item_bytes: usize,
) -> Result<(QueueSender<T>, QueueReceiver<T>)> {
    let capacity = count.checked_add(1).ok_or_else(|| Error::new(ErrorKind::InvalidArguments))?;
    if capacity > tokio::sync::Semaphore::MAX_PERMITS {
        return Err(Error::new(ErrorKind::InvalidArguments));
    }
    let (tx, rx) = tokio::sync::mpsc::channel(capacity);
    let shared = Arc::new(QueueShared {
        state: Mutex::new(QueueState::default()),
        limits: QueueLimits { count, bytes, max_item_bytes },
    });
    Ok((
        QueueSender { tx: QueueTx::Bounded(tx), shared: Some(shared) },
        QueueReceiver { rx: QueueRx::Bounded(rx), terminal_seen: false },
    ))
}

fn unbounded_queue<T>() -> (QueueSender<T>, QueueReceiver<T>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (
        QueueSender { tx: QueueTx::Unbounded(tx), shared: None },
        QueueReceiver { rx: QueueRx::Unbounded(rx), terminal_seen: false },
    )
}

pub(crate) struct EventReceiver {
    inner: QueueReceiver<Event>,
}

impl fmt::Debug for EventReceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("EventReceiver").finish_non_exhaustive()
    }
}

impl Unpin for EventReceiver {}

impl Stream for EventReceiver {
    type Item = Result<Event>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.get_mut().inner).poll_next(cx) {
            Poll::Ready(Some(Ok((event, _)))) => Poll::Ready(Some(Ok(event))),
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
pub(crate) fn test_receiver(count: usize, events: Vec<Event>) -> EventReceiver {
    let (tx, rx) = bounded_queue(count, usize::MAX, usize::MAX).unwrap();
    for event in events {
        let _ = tx.try_send(event, 1);
    }
    EventReceiver { inner: rx }
}

struct Subscription {
    child_objects: bool,
    tx: QueueSender<Event>,
}

struct Subscriptions {
    by_path: HashMap<String, Vec<Subscription>>,
    limits: Option<EventLimits>,
}

impl Subscriptions {
    fn new(limits: Option<EventLimits>) -> Self {
        Self { by_path: HashMap::new(), limits }
    }

    fn prune_closed(&mut self) {
        self.by_path.retain(|_, subscriptions| {
            subscriptions.retain(|subscription| !subscription.tx.is_closed());
            !subscriptions.is_empty()
        });
    }

    fn active_count(&mut self) -> usize {
        self.prune_closed();
        self.by_path.values().map(Vec::len).sum()
    }

    fn subscribe(&mut self, path: &str, child_objects: bool) -> Result<EventReceiver> {
        if let Some(limits) = self.limits {
            if self.active_count() >= limits.max_subscriptions {
                return Err(Error::new(ErrorKind::EventSubscriptionLimit));
            }
        } else {
            self.prune_closed();
        }

        let (tx, rx) = match self.limits {
            Some(limits) => bounded_queue(
                limits.subscriber_event_count,
                limits.subscriber_event_bytes,
                limits.max_event_bytes,
            )?,
            None => unbounded_queue(),
        };
        self.by_path.entry(path.to_owned()).or_default().push(Subscription { child_objects, tx });
        Ok(EventReceiver { inner: rx })
    }

    fn send_direct(&mut self, path: &str, event: Event, bytes: usize) {
        self.send(path, event, bytes, false);
    }

    fn send_children(&mut self, path: &str, event: Event, bytes: usize) {
        self.send(path, event, bytes, true);
    }

    fn send(&mut self, path: &str, event: Event, bytes: usize, children_only: bool) {
        let mut remove_path = false;
        if let Some(subscriptions) = self.by_path.get_mut(path) {
            subscriptions.retain(|subscription| {
                if children_only && !subscription.child_objects {
                    return true;
                }
                subscription.tx.try_send(event.clone(), bytes) == SendOutcome::Accepted
            });
            remove_path = subscriptions.is_empty();
        }
        if remove_path {
            self.by_path.remove(path);
        }
    }

    fn remove(&mut self, path: &str) -> bool {
        self.by_path.remove(path).is_some()
    }

    fn terminate_all(&mut self, error: Error) {
        for subscriptions in self.by_path.values() {
            for subscription in subscriptions {
                subscription.tx.terminate(error.clone());
            }
        }
        self.by_path.clear();
    }
}

/// D-Bus events subscription request.
pub(crate) struct SubscriptionReq {
    path: dbus::Path<'static>,
    child_objects: bool,
    ready_tx: oneshot::Sender<Result<EventReceiver>>,
}

async fn reject_subscriptions(mut sub_rx: mpsc::Receiver<SubscriptionReq>, error: Error) {
    while let Some(SubscriptionReq { ready_tx, .. }) = sub_rx.next().await {
        let _ = ready_tx.send(Err(error.clone()));
    }
}

pub(super) fn validate_limits(limits: EventLimits) -> Result<()> {
    let _ = limits
        .raw_event_count
        .checked_add(1)
        .filter(|capacity| *capacity <= tokio::sync::Semaphore::MAX_PERMITS)
        .ok_or_else(|| Error::new(ErrorKind::InvalidArguments))?;
    let _ = limits
        .subscriber_event_count
        .checked_add(1)
        .filter(|capacity| *capacity <= tokio::sync::Semaphore::MAX_PERMITS)
        .ok_or_else(|| Error::new(ErrorKind::InvalidArguments))?;
    Ok(())
}

fn message_len(message: &Message) -> usize {
    let mut len = 0;
    let result: std::result::Result<(), std::convert::Infallible> = message.marshal(|bytes| {
        len += bytes.len();
        Ok(())
    });
    match result {
        Ok(()) => len,
        Err(error) => match error {},
    }
}

fn message_queue(limits: Option<EventLimits>) -> Result<(QueueSender<Message>, QueueReceiver<Message>)> {
    match limits {
        Some(limits) => bounded_queue(limits.raw_event_count, limits.raw_event_bytes, limits.max_event_bytes),
        None => Ok(unbounded_queue()),
    }
}

fn enqueue_message(tx: &QueueSender<Message>, message: Message) -> SendOutcome {
    let bytes = if tx.shared.is_some() { message_len(&message) } else { 0 };
    tx.try_send(message, bytes)
}

fn dispatch_message(subscriptions: &mut Subscriptions, message: Message, bytes: usize) {
    if let (Some(object), Some(PropertiesPropertiesChanged { interface_name, changed_properties, .. })) =
        (message.path(), PropertiesPropertiesChanged::from_message(&message))
    {
        let event = Event::PropertiesChanged {
            object: object.clone().into_static(),
            interface: interface_name,
            changed: changed_properties,
        };
        log::trace!("Event: {:?}", &event);
        subscriptions.send_direct(&object, event, bytes);
    }

    if let Some(ObjectManagerInterfacesAdded { object, interfaces }) =
        ObjectManagerInterfacesAdded::from_message(&message)
    {
        let parent = parent_path(&object);
        let event = Event::ObjectAdded { object, interfaces: interfaces.into_keys().collect() };
        log::trace!("Event: {:?}", &event);
        subscriptions.send_children(&parent, event, bytes);
    }

    if let Some(ObjectManagerInterfacesRemoved { object, interfaces, .. }) =
        ObjectManagerInterfacesRemoved::from_message(&message)
    {
        if subscriptions.remove(&object) {
            log::trace!("Event subscription for {} ended because object was removed", &object);
        }
        let parent = parent_path(&object);
        let event = Event::ObjectRemoved { object, interfaces: interfaces.into_iter().collect() };
        log::trace!("Event: {:?}", &event);
        subscriptions.send_children(&parent, event, bytes);
    }
}

impl Event {
    /// Spawns a task that handles events for the specified connection.
    pub(crate) async fn handle_connection(
        connection: Arc<SyncConnection>, mut sub_rx: mpsc::Receiver<SubscriptionReq>, limits: Option<EventLimits>,
    ) -> Result<()> {
        if let Some(limits) = limits {
            validate_limits(limits)?;
        }

        lazy_static! {
            static ref SERVICE_NAME_BUS: BusName<'static> = BusName::new(SERVICE_NAME).unwrap();
            static ref SERVICE_NAME_REF: Option<&'static BusName<'static>> = Some(&SERVICE_NAME_BUS);
        }

        let (msg_tx, mut msg_rx) = message_queue(limits)?;
        let handle_msg = move |message: Message| {
            let _ = enqueue_message(&msg_tx, message);
            true
        };

        let rule_add = ObjectManagerInterfacesAdded::match_rule(*SERVICE_NAME_REF, None);
        let msg_match_add = connection.add_match(rule_add).await?.msg_cb(handle_msg.clone());
        let rule_removed = ObjectManagerInterfacesRemoved::match_rule(*SERVICE_NAME_REF, None);
        let msg_match_removed = connection.add_match(rule_removed).await?.msg_cb(handle_msg.clone());
        let rule_prop = PropertiesPropertiesChanged::match_rule(*SERVICE_NAME_REF, None);
        let msg_match_prop = connection.add_match(rule_prop).await?.msg_cb(handle_msg);

        tokio::spawn(async move {
            log::trace!("Starting event loop for {}", &connection.unique_name());
            let mut subscriptions = Subscriptions::new(limits);

            let terminal_error = loop {
                select! {
                    message = msg_rx.next() => match message {
                        Some(Ok((message, bytes))) => dispatch_message(&mut subscriptions, message, bytes),
                        Some(Err(error)) => {
                            subscriptions.terminate_all(error.clone());
                            break Some(error);
                        }
                        None => break None,
                    },
                    request = sub_rx.next() => match request {
                        Some(SubscriptionReq { path, child_objects, ready_tx }) => {
                            log::trace!("Adding event subscription for {} with child_objects={:?}", &path, child_objects);
                            let result = subscriptions.subscribe(&path, child_objects);
                            if ready_tx.send(result).is_err() {
                                subscriptions.prune_closed();
                            }
                        }
                        None => break None,
                    }
                }
            };

            let _ = connection.remove_match(msg_match_add.token()).await;
            let _ = connection.remove_match(msg_match_removed.token()).await;
            let _ = connection.remove_match(msg_match_prop.token()).await;
            if let Some(error) = terminal_error {
                reject_subscriptions(sub_rx, error).await;
            }
            log::trace!("Terminated event loop for {}", &connection.unique_name());
        });

        Ok(())
    }

    /// Subscribe to D-Bus events for specified path.
    pub(crate) async fn subscribe(
        sub_tx: &mut mpsc::Sender<SubscriptionReq>, path: dbus::Path<'static>, child_objects: bool,
    ) -> Result<EventReceiver> {
        let (ready_tx, ready_rx) = oneshot::channel();
        sub_tx
            .send(SubscriptionReq { path, child_objects, ready_tx })
            .await
            .map_err(|_| Error::new(ErrorKind::Internal(InternalErrorKind::DBusConnectionLost)))?;
        ready_rx.await.map_err(|_| Error::new(ErrorKind::Internal(InternalErrorKind::DBusConnectionLost)))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn limits() -> EventLimits {
        EventLimits {
            max_subscriptions: 2,
            raw_event_count: 2,
            raw_event_bytes: 8,
            max_event_bytes: 4,
            subscriber_event_count: 1,
            subscriber_event_bytes: 4,
        }
    }

    fn event(value: &str) -> Event {
        Event::PropertiesChanged {
            object: "/org/bluez/hci0/dev_test".into(),
            interface: value.to_owned(),
            changed: Default::default(),
        }
    }

    fn properties_message(path: &str, interface: &str) -> Message {
        PropertiesPropertiesChanged {
            interface_name: interface.to_owned(),
            changed_properties: Default::default(),
            invalidated_properties: Vec::new(),
        }
        .to_emit_message(&path.into())
    }

    fn assert_overflow(error: crate::Error) {
        assert_eq!(error.kind, crate::ErrorKind::EventQueueOverflow);
    }

    fn assert_event(actual: Event, expected_interface: &str) {
        match actual {
            Event::PropertiesChanged { interface, .. } => assert_eq!(interface, expected_interface),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn bounded_config_rejects_event_count_that_cannot_reserve_terminal_slot() {
        let mut invalid = limits();
        invalid.raw_event_count = usize::MAX;
        assert_eq!(validate_limits(invalid).unwrap_err().kind, crate::ErrorKind::InvalidArguments);

        invalid = limits();
        invalid.subscriber_event_count = usize::MAX;
        assert_eq!(validate_limits(invalid).unwrap_err().kind, crate::ErrorKind::InvalidArguments);
    }

    #[tokio::test]
    async fn raw_count_overflow_preserves_accepted_order_then_reports_terminal_error() {
        let (tx, mut rx) = bounded_queue(2, 16, 8).unwrap();
        assert_eq!(tx.try_send(1, 1), SendOutcome::Accepted);
        assert_eq!(tx.try_send(2, 1), SendOutcome::Accepted);
        assert_eq!(tx.try_send(3, 1), SendOutcome::Overflow);

        assert_eq!(rx.next().await.unwrap().unwrap(), (1, 1));
        assert_eq!(rx.next().await.unwrap().unwrap(), (2, 1));
        assert_overflow(rx.next().await.unwrap().unwrap_err());
        assert!(rx.next().await.is_none());
    }

    #[tokio::test]
    async fn raw_byte_overflow_preserves_accepted_order_then_reports_terminal_error() {
        let (tx, mut rx) = bounded_queue(4, 3, 3).unwrap();
        assert_eq!(tx.try_send(1, 2), SendOutcome::Accepted);
        assert_eq!(tx.try_send(2, 1), SendOutcome::Accepted);
        assert_eq!(tx.try_send(3, 1), SendOutcome::Overflow);

        assert_eq!(rx.next().await.unwrap().unwrap(), (1, 2));
        assert_eq!(rx.next().await.unwrap().unwrap(), (2, 1));
        assert_overflow(rx.next().await.unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn marshalled_dbus_size_enforces_raw_byte_limit() {
        let message = properties_message("/test", "first");
        let bytes = message_len(&message);
        let mut limits = limits();
        limits.raw_event_bytes = bytes - 1;
        limits.max_event_bytes = bytes;
        let (tx, mut rx) = message_queue(Some(limits)).unwrap();

        assert_eq!(enqueue_message(&tx, message), SendOutcome::Overflow);
        assert_overflow(rx.next().await.unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn single_event_limit_rejects_before_raw_retention() {
        let (tx, mut rx) = bounded_queue::<u8>(2, 16, 3).unwrap();
        assert_eq!(tx.try_send(1, 4), SendOutcome::Overflow);
        assert_eq!(tx.usage(), (0, 0));
        assert_overflow(rx.next().await.unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn subscriber_overflow_ends_only_that_subscription() {
        let mut subs = Subscriptions::new(Some(limits()));
        let mut slow = subs.subscribe("/test", false).unwrap();
        let mut active = subs.subscribe("/test", false).unwrap();

        subs.send_direct("/test", event("first"), 1);
        assert_event(active.next().await.unwrap().unwrap(), "first");
        subs.send_direct("/test", event("second"), 1);

        assert_event(slow.next().await.unwrap().unwrap(), "first");
        assert_overflow(slow.next().await.unwrap().unwrap_err());
        assert!(slow.next().await.is_none());
        assert_event(active.next().await.unwrap().unwrap(), "second");
        assert_eq!(subs.active_count(), 1);
    }

    #[tokio::test]
    async fn parsed_dbus_message_enforces_subscriber_event_size_limit() {
        let message = properties_message("/test", "first");
        let bytes = message_len(&message);
        let mut limits = limits();
        limits.subscriber_event_count = 2;
        limits.subscriber_event_bytes = bytes * 2;
        limits.max_event_bytes = bytes - 1;
        let mut subscriptions = Subscriptions::new(Some(limits));
        let mut receiver = subscriptions.subscribe("/test", false).unwrap();

        dispatch_message(&mut subscriptions, message, bytes);

        assert_overflow(receiver.next().await.unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn parsed_dbus_messages_enforce_subscriber_byte_limit() {
        let first = properties_message("/test", "first");
        let bytes = message_len(&first);
        let second = properties_message("/test", "first");
        let mut limits = limits();
        limits.subscriber_event_count = 2;
        limits.subscriber_event_bytes = bytes * 2 - 1;
        limits.max_event_bytes = bytes;
        let mut subscriptions = Subscriptions::new(Some(limits));
        let mut receiver = subscriptions.subscribe("/test", false).unwrap();

        dispatch_message(&mut subscriptions, first, bytes);
        dispatch_message(&mut subscriptions, second, bytes);

        assert_event(receiver.next().await.unwrap().unwrap(), "first");
        assert_overflow(receiver.next().await.unwrap().unwrap_err());
    }

    #[tokio::test]
    async fn raw_overflow_ends_every_subscription() {
        let mut subs = Subscriptions::new(Some(limits()));
        let mut first = subs.subscribe("/first", false).unwrap();
        let mut second = subs.subscribe("/second", false).unwrap();

        subs.terminate_all(crate::Error::new(crate::ErrorKind::EventQueueOverflow));

        assert_overflow(first.next().await.unwrap().unwrap_err());
        assert_overflow(second.next().await.unwrap().unwrap_err());
        assert!(first.next().await.is_none());
        assert!(second.next().await.is_none());
    }

    #[tokio::test]
    async fn terminal_dispatcher_rejects_late_subscriptions_with_same_error() {
        let (mut sub_tx, sub_rx) = mpsc::channel(1);
        tokio::spawn(reject_subscriptions(sub_rx, Error::new(ErrorKind::EventQueueOverflow)));

        let error = Event::subscribe(&mut sub_tx, "/test".into(), false).await.unwrap_err();

        assert_overflow(error);
    }

    #[tokio::test]
    async fn subscription_limit_rejects_only_the_new_request() {
        let mut one = limits();
        one.max_subscriptions = 1;
        let mut subs = Subscriptions::new(Some(one));
        let mut accepted = subs.subscribe("/accepted", false).unwrap();

        let error = subs.subscribe("/rejected", false).unwrap_err();
        assert_eq!(error.kind, crate::ErrorKind::EventSubscriptionLimit);

        subs.send_direct("/accepted", event("still-active"), 1);
        assert_event(accepted.next().await.unwrap().unwrap(), "still-active");
    }

    #[test]
    fn dropping_subscription_releases_its_slot() {
        let mut one = limits();
        one.max_subscriptions = 1;
        let mut subs = Subscriptions::new(Some(one));
        let first = subs.subscribe("/first", false).unwrap();
        drop(first);

        let second = subs.subscribe("/second", false).unwrap();
        assert_eq!(subs.active_count(), 1);
        drop(second);
    }

    #[tokio::test]
    async fn no_event_follows_terminal_overflow() {
        let (tx, mut rx) = bounded_queue(1, 8, 8).unwrap();
        assert_eq!(tx.try_send(1, 1), SendOutcome::Accepted);
        assert_eq!(tx.try_send(2, 1), SendOutcome::Overflow);
        assert_eq!(tx.try_send(3, 1), SendOutcome::Terminated);

        assert_eq!(rx.next().await.unwrap().unwrap(), (1, 1));
        assert_overflow(rx.next().await.unwrap().unwrap_err());
        assert!(rx.next().await.is_none());
    }

    #[test]
    fn dropping_queues_releases_all_count_and_byte_charges() {
        let (tx, rx) = bounded_queue(2, 8, 8).unwrap();
        assert_eq!(tx.try_send(1, 2), SendOutcome::Accepted);
        assert_eq!(tx.try_send(2, 3), SendOutcome::Accepted);
        assert_eq!(tx.usage(), (2, 5));

        drop(rx);
        assert_eq!(tx.usage(), (0, 0));
    }

    #[test]
    fn unbounded_queue_has_no_accounting_state() {
        let (tx, _rx) = unbounded_queue::<u8>();

        assert!(tx.shared.is_none());
    }
}
