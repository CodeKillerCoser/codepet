use tokio::net::UdpSocket;

use super::*;

#[cfg(target_os = "macos")]
async fn send_udp_nonblocking<F>(mut op: F) -> std::io::Result<usize>
where
    F: FnMut() -> std::io::Result<usize>,
{
    // On macOS (XNU + kqueue EV_CLEAR), UDP output bypasses so->so_snd. Once
    // sendto() returns EAGAIN/EWOULDBLOCK and tokio clears WRITABLE readiness,
    // kqueue never delivers another EVFILT_WRITE event, causing tokio's
    // UdpSocket::send / send_to to hang forever. Call the non-blocking socket
    // directly with a short bounded backoff instead of awaiting EVFILT_WRITE.
    const BACKOFF_MS: [u64; 3] = [2, 5, 10];
    let mut attempt = 0;
    loop {
        match op() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if attempt >= BACKOFF_MS.len() {
                    return Err(err);
                }
                tokio::time::sleep(std::time::Duration::from_millis(BACKOFF_MS[attempt])).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

#[async_trait]
impl Conn for UdpSocket {
    async fn connect(&self, addr: SocketAddr) -> Result<()> {
        Ok(self.connect(addr).await?)
    }

    async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.recv(buf).await?)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        Ok(self.recv_from(buf).await?)
    }

    async fn send(&self, buf: &[u8]) -> Result<usize> {
        #[cfg(target_os = "macos")]
        {
            use std::mem::ManuallyDrop;
            use std::os::unix::io::{AsRawFd, FromRawFd};
            let fd = self.as_raw_fd();
            return Ok(send_udp_nonblocking(|| {
                // SAFETY: `self` remains alive for the duration of this async call,
                // ManuallyDrop prevents closing the borrowed fd, and tokio's UdpSocket
                // is already configured non-blocking.
                let sock = ManuallyDrop::new(unsafe { std::net::UdpSocket::from_raw_fd(fd) });
                sock.send(buf)
            })
            .await?);
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(self.send(buf).await?)
        }
    }

    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> Result<usize> {
        #[cfg(target_os = "macos")]
        {
            use std::mem::ManuallyDrop;
            use std::os::unix::io::{AsRawFd, FromRawFd};
            let fd = self.as_raw_fd();
            return Ok(send_udp_nonblocking(|| {
                // SAFETY: `self` remains alive for the duration of this async call,
                // ManuallyDrop prevents closing the borrowed fd, and tokio's UdpSocket
                // is already configured non-blocking.
                let sock = ManuallyDrop::new(unsafe { std::net::UdpSocket::from_raw_fd(fd) });
                sock.send_to(buf, target)
            })
            .await?);
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(self.send_to(buf, target).await?)
        }
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr()?)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn conn_send_to_does_not_hang_after_cleared_writable_readiness() {
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dst = receiver.local_addr().unwrap();

        let sent = Conn::send_to(&sender, b"first", dst).await.unwrap();
        assert_eq!(sent, 5);
        let mut buf = [0u8; 32];
        let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"first");

        // Simulate a single WouldBlock clearing tokio's cached WRITABLE readiness
        // (which permanently stalls tokio::net::UdpSocket::send_to on macOS kqueue).
        let _ = sender.try_io(tokio::io::Interest::WRITABLE, || -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        });

        let sent = tokio::time::timeout(
            Duration::from_secs(1),
            Conn::send_to(&sender, b"second", dst),
        )
        .await
        .expect("Conn::send_to must not hang after WouldBlock")
        .unwrap();
        assert_eq!(sent, 6);
        let (n, _) = receiver.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"second");
    }
}
