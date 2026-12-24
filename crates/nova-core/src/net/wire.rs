//! Native workers own their stream. Only the swarm thread drives libp2p.
use super::*;
use futures::{future, AsyncReadExt, AsyncWriteExt};

pub(super) enum Wire {
    Tcp(TcpStream),
    Internet(Box<libp2p::swarm::Stream>),
}

pub(crate) fn wait_io<T>(wait: Duration, work: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
    futures::executor::block_on(async {
        match future::select(std::pin::pin!(work), futures_timer::Delay::new(wait)).await {
            future::Either::Left((result, _)) => result,
            future::Either::Right(_) => Err(io::ErrorKind::TimedOut.into()),
        }
    })
}

impl Wire {
    pub(super) fn read(&mut self, buf: &mut [u8], wait: Duration) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => {
                socket.set_read_timeout(Some(wait))?;
                socket.read(buf)
            }
            Self::Internet(stream) => wait_io(wait, stream.read(buf)),
        }
    }

    pub(super) fn write(&mut self, data: &[u8], wait: Duration) -> io::Result<usize> {
        match self {
            Self::Tcp(socket) => {
                socket.set_write_timeout(Some(wait))?;
                socket.write(data)
            }
            Self::Internet(stream) => wait_io(wait, async {
                let n = stream.write(data).await?;
                stream.flush().await?;
                Ok(n)
            }),
        }
    }
}
