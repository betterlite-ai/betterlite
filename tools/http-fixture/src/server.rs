use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::FixtureError;
use crate::request::{Request, read_request};

pub const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[expect(
    clippy::partial_pub_fields,
    reason = "the listener and the join handle stay private while the address is public, and a getter for the address is a one-line function the hooks refuse"
)]
pub struct Serving<Answered = Request> {
    pub address: SocketAddr,
    listener: Arc<TcpListener>,
    request: JoinHandle<Result<Answered, FixtureError>>,
}

pub fn serve(answer: Vec<u8>, pause: Duration) -> Result<Serving, FixtureError> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let shared = Arc::new(listener);
    let server = Arc::clone(&shared);
    let request = thread::Builder::new()
        .name("http-fixture".to_owned())
        .spawn(move || answer_once(&server, &answer, pause))?;
    Ok(Serving {
        address,
        listener: shared,
        request,
    })
}

// one connection per answer, in order, for a client that retries against the same address
pub fn serve_each(answers: Vec<Vec<u8>>) -> Result<Serving<Vec<Request>>, FixtureError> {
    let shared = Arc::new(TcpListener::bind("127.0.0.1:0")?);
    let server = Arc::clone(&shared);
    let request = thread::Builder::new()
        .name("http-fixture-each".to_owned())
        .spawn(move || {
            let mut requests = Vec::new();
            for answer in &answers {
                requests.push(answer_once(&server, answer, Duration::ZERO)?);
            }
            Ok(requests)
        })?;
    Ok(Serving {
        address: shared.local_addr()?,
        listener: shared,
        request,
    })
}

fn answer_once(
    listener: &TcpListener,
    answer: &[u8],
    pause: Duration,
) -> Result<Request, FixtureError> {
    let (mut stream, _peer) = listener.accept()?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let request = read_request(&mut stream)?;
    thread::sleep(pause);
    // a client that gave up during the pause has closed the socket, and the test asserts the client's own result
    let _written = stream.write_all(answer);
    Ok(request)
}

impl<Answered> Serving<Answered> {
    pub fn finish(self) -> Result<Answered, FixtureError> {
        drop(TcpStream::connect(self.listener.local_addr()?)?);
        self.request
            .join()
            .map_err(|_panicked| FixtureError::Panicked)?
    }
}

mod tests;
