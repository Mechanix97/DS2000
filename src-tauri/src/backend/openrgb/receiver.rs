//! Listens for the colours OpenRGB sends over E1.31.

use crate::e131;
use crate::{LED_COUNT, UNIVERSE};

use common::rgb_update::LedRgb;

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// The colours OpenRGB last sent, mute LED first.
pub type Colours = [LedRgb; LED_COUNT];

/// Largest E1.31 data packet: the headers, the start code and 512 levels.
const MAX_PACKET: usize = 638;

/// Receives OpenRGB's colours until dropped.
///
/// Dropping it stops the task and frees the port, so another program can take it while the
/// OpenRGB mode is off.
pub struct Receiver {
    task: JoinHandle<()>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Receiver {
    /// Takes the E1.31 port on the loopback interface and publishes every new pair of colours on
    /// `colours`.
    ///
    /// Only loopback: OpenRGB runs on this computer, and nothing on the network has any business
    /// lighting the device. Fails when the port is taken, for instance by another sACN receiver.
    pub async fn start(colours: watch::Sender<Colours>) -> io::Result<Self> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, e131::PORT));
        let socket = UdpSocket::bind(address).await?;
        info!("Listening for OpenRGB on {address}");
        Ok(Self {
            task: tokio::spawn(receive(socket, colours)),
        })
    }
}

async fn receive(socket: UdpSocket, colours: watch::Sender<Colours>) {
    let mut buffer = [0u8; MAX_PACKET];
    let mut heard = false;
    loop {
        let length = match socket.recv(&mut buffer).await {
            Ok(length) => length,
            Err(err) => {
                // On Windows a UDP socket reports an ICMP "port unreachable" from an earlier send
                // as an error on the next receive. Nothing is sent here, but there is no reason to
                // stop listening over it either.
                debug!("E1.31 receive error: {err}");
                continue;
            }
        };
        let Some(new) = colours_from(&buffer[..length]) else {
            continue;
        };
        if !heard {
            heard = true;
            info!("Receiving colours from OpenRGB");
        }
        colours.send_if_modified(|current| {
            let changed = *current != new;
            *current = new;
            changed
        });
        if colours.is_closed() {
            warn!("Nobody reads OpenRGB's colours any more, stopping the receiver");
            return;
        }
    }
}

/// The colours a packet carries for the DS2000, or `None` if it carries none.
pub fn colours_from(packet: &[u8]) -> Option<Colours> {
    let frame = e131::parse(packet)?;
    if frame.universe != UNIVERSE {
        return None;
    }
    // The device starts at channel 1, three channels per LED in red, green, blue order.
    let levels = frame.slots.get(..LED_COUNT * 3)?;
    let mut colours = Colours::default();
    for (colour, rgb) in colours.iter_mut().zip(levels.chunks_exact(3)) {
        *colour = LedRgb {
            red: rgb[0],
            green: rgb[1],
            blue: rgb[2],
        };
    }
    Some(colours)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::e131::tests::packet;

    #[test]
    fn the_first_six_channels_are_the_mute_then_the_deafen_led() {
        let colours = colours_from(&packet(UNIVERSE, 0, &[1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(
            colours,
            Some([
                LedRgb {
                    red: 1,
                    green: 2,
                    blue: 3
                },
                LedRgb {
                    red: 4,
                    green: 5,
                    blue: 6
                },
            ])
        );
    }

    #[test]
    fn another_universe_is_someone_else_s() {
        assert_eq!(
            colours_from(&packet(UNIVERSE + 1, 0, &[1, 2, 3, 4, 5, 6])),
            None
        );
    }

    #[test]
    fn too_few_channels_light_nothing() {
        assert_eq!(colours_from(&packet(UNIVERSE, 0, &[1, 2, 3, 4, 5])), None);
    }

    /// Needs UDP port 5568 on loopback to be free.
    #[tokio::test]
    #[ignore]
    async fn colours_sent_to_the_port_are_published() {
        let (sender, mut colours) = watch::channel(Colours::default());
        let _receiver = Receiver::start(sender).await.expect("port is free");

        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("binds");
        socket
            .send_to(
                &packet(UNIVERSE, 0, &[10, 20, 30, 40, 50, 60]),
                (Ipv4Addr::LOCALHOST, e131::PORT),
            )
            .await
            .expect("sends");

        tokio::time::timeout(std::time::Duration::from_secs(2), colours.changed())
            .await
            .expect("arrives in time")
            .expect("sender alive");
        assert_eq!(colours.borrow()[1].blue, 60);
    }
}
