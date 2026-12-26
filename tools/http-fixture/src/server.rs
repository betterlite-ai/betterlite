use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::FixtureError;
use crate::request::{RawRequest, Request, read_raw_request, read_request};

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

// every connection until finish, each answered by the caller from its request and this server's own address
pub fn record<Answer>(mut answer: Answer) -> Result<Serving<Vec<RawRequest>>, FixtureError>
where
    Answer: FnMut(&RawRequest, SocketAddr) -> Vec<u8> + Send + 'static,
{
    let shared = Arc::new(TcpListener::bind("127.0.0.1:0")?);
    let server = Arc::clone(&shared);
    let address = shared.local_addr()?;
    let request = thread::Builder::new()
        .name("http-fixture-record".to_owned())
        .spawn(move || record_until_finished(&server, address, &mut answer))?;
    Ok(Serving {
        address,
        listener: shared,
        request,
    })
}

fn record_until_finished<Answer>(
    listener: &TcpListener,
    address: SocketAddr,
    answer: &mut Answer,
) -> Result<Vec<RawRequest>, FixtureError>
where
    Answer: FnMut(&RawRequest, SocketAddr) -> Vec<u8>,
{
    let mut requests = Vec::new();
    loop {
        let (mut stream, _peer) = listener.accept()?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        let received = match read_raw_request(&mut stream) {
            Ok(received) => received,
            // finish connects and closes without a request, which ends the recording
            Err(FixtureError::NoRequest) => return Ok(requests),
            Err(error) => return Err(error),
        };
        let _written = stream.write_all(&answer(&received, address));
        requests.push(received);
    }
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
