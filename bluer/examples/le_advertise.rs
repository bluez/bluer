//! Perform a Bluetooth LE advertisement.

use bluer::adv::Advertisement;
use bluer::{EventLimits, SessionConfig};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::main(flavor = "current_thread")]
async fn main() -> bluer::Result<()> {
    env_logger::init();
    let session = bluer::Session::new_with_config(SessionConfig {
        event_limits: Some(EventLimits {
            max_subscriptions: 64,
            raw_event_count: 256,
            raw_event_bytes: 1024 * 1024,
            max_event_bytes: 64 * 1024,
            subscriber_event_count: 64,
            subscriber_event_bytes: 256 * 1024,
        }),
    })
    .await?;
    let adapter = session.default_adapter().await?;
    adapter.set_powered(true).await?;

    println!("Advertising on Bluetooth adapter {} with address {}", adapter.name(), adapter.address().await?);
    let le_advertisement = Advertisement {
        advertisement_type: bluer::adv::Type::Peripheral,
        service_uuids: vec!["123e4567-e89b-12d3-a456-426614174000".parse().unwrap()].into_iter().collect(),
        discoverable: Some(true),
        local_name: Some("le_advertise".to_string()),
        ..Default::default()
    };
    println!("{:?}", &le_advertisement);
    let handle = adapter.advertise(le_advertisement).await?;

    println!("Press enter to quit");
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    let _ = lines.next_line().await;

    println!("Removing advertisement");
    println!("Removal result: {:?}", handle.unregister().await?);

    Ok(())
}
