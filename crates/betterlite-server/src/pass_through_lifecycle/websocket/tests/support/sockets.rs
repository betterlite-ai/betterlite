pub(super) struct FakeClient {
    events: Arc<Mutex<Vec<String>>>,
    state: Mutex<ClientState>,
}

struct ClientState {
    frames: VecDeque<Result<ClientFrame, SocketError>>,
    sent_text: Vec<String>,
    sent_bytes: Vec<Bytes>,
    closes: Vec<(u16, String)>,
    accepts: usize,
    accept_error: Option<SocketError>,
    send_error: Option<SocketError>,
    close_error: Option<SocketError>,
    headers: HeaderMap,
    client_state: WebSocketState,
    application_state: WebSocketState,
}

impl FakeClient {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            state: Mutex::new(ClientState {
                frames: VecDeque::new(),
                sent_text: Vec::new(),
                sent_bytes: Vec::new(),
                closes: Vec::new(),
                accepts: 0,
                accept_error: None,
                send_error: None,
                close_error: None,
                headers: HeaderMap::new(),
                client_state: WebSocketState::Connected,
                application_state: WebSocketState::Connected,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, ClientState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn push_text(&self, text: &str) {
        self.push(Ok(ClientFrame::Text(text.to_owned())));
    }

    pub(super) fn push_binary(&self, bytes: &[u8]) {
        self.push(Ok(ClientFrame::Binary(Bytes::copy_from_slice(bytes))));
    }

    pub(super) fn push_other(&self) {
        self.push(Ok(ClientFrame::Other));
    }

    pub(super) fn push_disconnect(&self) {
        self.push(Ok(ClientFrame::Disconnect));
    }

    pub(super) fn push_error(&self, message: &str) {
        self.push(Err(SocketError {
            message: message.to_owned(),
        }));
    }

    fn push(&self, frame: Result<ClientFrame, SocketError>) {
        self.lock().frames.push_back(frame);
    }

    pub(super) fn set_headers(&self, headers: HeaderMap) {
        self.lock().headers = headers;
    }

    pub(super) fn fail_accept(&self, message: &str) {
        self.lock().accept_error = Some(SocketError {
            message: message.to_owned(),
        });
    }

    pub(super) fn fail_send(&self, message: &str) {
        self.lock().send_error = Some(SocketError {
            message: message.to_owned(),
        });
    }

    pub(super) fn fail_close(&self, message: &str) {
        self.lock().close_error = Some(SocketError {
            message: message.to_owned(),
        });
    }

    pub(super) fn set_states(&self, client: WebSocketState, application: WebSocketState) {
        let mut state = self.lock();
        state.client_state = client;
        state.application_state = application;
    }

    pub(super) fn accepts(&self) -> usize {
        self.lock().accepts
    }

    pub(super) fn sent_text(&self) -> Vec<String> {
        self.lock().sent_text.clone()
    }

    pub(super) fn sent_bytes(&self) -> Vec<Bytes> {
        self.lock().sent_bytes.clone()
    }

    pub(super) fn closes(&self) -> Vec<(u16, String)> {
        self.lock().closes.clone()
    }
}

#[async_trait]
impl ClientSocket for FakeClient {
    async fn accept(&self) -> Result<(), SocketError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("accept".to_owned());
        let error = self.lock().accept_error.clone();
        if let Some(error) = error {
            return Err(error);
        }
        self.lock().accepts += 1;
        Ok(())
    }

    async fn receive(&self) -> Result<ClientFrame, SocketError> {
        let frame = self.lock().frames.pop_front();
        match frame {
            Some(Ok(ClientFrame::Disconnect)) => {
                self.set_states(WebSocketState::Disconnected, WebSocketState::Disconnected);
                Ok(ClientFrame::Disconnect)
            }
            Some(frame) => frame,
            None => pending::<Result<ClientFrame, SocketError>>().await,
        }
    }

    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        let mut state = self.lock();
        if let Some(error) = state.send_error.clone() {
            return Err(error);
        }
        state.sent_text.push(text.to_owned());
        drop(state);
        Ok(())
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        let mut state = self.lock();
        if let Some(error) = state.send_error.clone() {
            return Err(error);
        }
        state.sent_bytes.push(bytes);
        drop(state);
        Ok(())
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        let mut state = self.lock();
        state.closes.push((code, reason.to_owned()));
        if let Some(error) = state.close_error.clone() {
            return Err(error);
        }
        state.client_state = WebSocketState::Disconnected;
        state.application_state = WebSocketState::Disconnected;
        drop(state);
        Ok(())
    }

    fn headers(&self) -> HeaderMap {
        self.lock().headers.clone()
    }

    fn client_state(&self) -> WebSocketState {
        self.lock().client_state
    }

    fn application_state(&self) -> WebSocketState {
        self.lock().application_state
    }
}

pub(super) struct FakeUpstream {
    state: Mutex<UpstreamState>,
}

struct UpstreamState {
    events: VecDeque<Result<UpstreamEvent, SocketError>>,
    sent_text: Vec<String>,
    sent_bytes: Vec<Bytes>,
    closes: usize,
    send_error: Option<SocketError>,
    close_error: Option<SocketError>,
}

impl FakeUpstream {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(UpstreamState {
                events: VecDeque::new(),
                sent_text: Vec::new(),
                sent_bytes: Vec::new(),
                closes: 0,
                send_error: None,
                close_error: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, UpstreamState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn push_text(&self, text: &str) {
        self.push(Ok(UpstreamEvent::Text(text.to_owned())));
    }

    pub(super) fn push_binary(&self, bytes: &[u8]) {
        self.push(Ok(UpstreamEvent::Binary(Bytes::copy_from_slice(bytes))));
    }

    pub(super) fn push_close(&self, close: Option<CloseFrame>) {
        self.push(Ok(UpstreamEvent::Closed(close)));
    }

    pub(super) fn push_error(&self, message: &str) {
        self.push(Err(SocketError {
            message: message.to_owned(),
        }));
    }

    fn push(&self, event: Result<UpstreamEvent, SocketError>) {
        self.lock().events.push_back(event);
    }

    pub(super) fn fail_send(&self, message: &str) {
        self.lock().send_error = Some(SocketError {
            message: message.to_owned(),
        });
    }

    pub(super) fn fail_close(&self, message: &str) {
        self.lock().close_error = Some(SocketError {
            message: message.to_owned(),
        });
    }

    pub(super) fn sent_text(&self) -> Vec<String> {
        self.lock().sent_text.clone()
    }

    pub(super) fn sent_bytes(&self) -> Vec<Bytes> {
        self.lock().sent_bytes.clone()
    }

    pub(super) fn closes(&self) -> usize {
        self.lock().closes
    }
}

pub(super) struct SharedUpstream(Arc<FakeUpstream>);

#[async_trait]
impl UpstreamSocket for SharedUpstream {
    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        let mut state = self.0.lock();
        if let Some(error) = state.send_error.clone() {
            return Err(error);
        }
        state.sent_text.push(text.to_owned());
        drop(state);
        Ok(())
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        let mut state = self.0.lock();
        if let Some(error) = state.send_error.clone() {
            return Err(error);
        }
        state.sent_bytes.push(bytes);
        drop(state);
        Ok(())
    }

    async fn recv(&self) -> Result<UpstreamEvent, SocketError> {
        let event = self.0.lock().events.pop_front();
        match event {
            Some(event) => event,
            None => pending::<Result<UpstreamEvent, SocketError>>().await,
        }
    }

    async fn close(&self) -> Result<(), SocketError> {
        let mut state = self.0.lock();
        state.closes += 1;
        if let Some(error) = state.close_error.clone() {
            return Err(error);
        }
        drop(state);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) enum ConnectBehavior {
    Accept,
    Rejected { status: u16 },
    Failed(String),
}

pub(super) struct RecordingConnector {
    events: Arc<Mutex<Vec<String>>>,
    upstream: Arc<FakeUpstream>,
    behavior: Mutex<ConnectBehavior>,
    calls: Mutex<Vec<(Url, IndexMap<String, String>)>>,
}

impl RecordingConnector {
    fn new(events: Arc<Mutex<Vec<String>>>, upstream: Arc<FakeUpstream>) -> Arc<Self> {
        Arc::new(Self {
            events,
            upstream,
            behavior: Mutex::new(ConnectBehavior::Accept),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn reject(&self, status: u16) {
        *self.behavior.lock().unwrap_or_else(PoisonError::into_inner) =
            ConnectBehavior::Rejected { status };
    }

    pub(super) fn fail(&self, message: &str) {
        *self.behavior.lock().unwrap_or_else(PoisonError::into_inner) =
            ConnectBehavior::Failed(message.to_owned());
    }

    pub(super) fn calls(&self) -> Vec<(Url, IndexMap<String, String>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn headers(&self) -> IndexMap<String, String> {
        self.calls()
            .first()
            .map_or_else(IndexMap::new, |(_, headers)| headers.clone())
    }
}

#[async_trait]
impl UpstreamConnector for RecordingConnector {
    async fn connect(
        &self,
        target: &Url,
        headers: &IndexMap<String, String>,
    ) -> Result<Box<dyn UpstreamSocket>, ConnectError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("connect".to_owned());
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((target.clone(), headers.clone()));
        let behavior = self
            .behavior
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match behavior {
            ConnectBehavior::Accept => Ok(Box::new(SharedUpstream(Arc::clone(&self.upstream)))),
            ConnectBehavior::Rejected { status } => Err(ConnectError::Rejected { status }),
            ConnectBehavior::Failed(message) => Err(ConnectError::Failed(message)),
        }
    }
}
