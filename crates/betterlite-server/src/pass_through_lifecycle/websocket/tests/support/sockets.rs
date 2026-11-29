#[derive(Default)]
pub(super) struct SocketShared {
    sent_text: Mutex<Vec<String>>,
    sent_bytes: Mutex<Vec<Bytes>>,
    closes: Mutex<Vec<(u16, String)>>,
    send_error: Mutex<Option<SocketError>>,
    close_error: Mutex<Option<SocketError>>,
}

impl SocketShared {
    fn send_text(&self, text: &str) -> Result<(), SocketError> {
        self.check_send()?;
        self.push_text(text);
        Ok(())
    }

    fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        self.check_send()?;
        self.push_bytes(bytes);
        Ok(())
    }

    fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        self.push_close(code, reason);
        self.check_close()
    }

    fn push_text(&self, text: &str) {
        self.sent_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text.to_owned());
    }

    fn push_bytes(&self, bytes: Bytes) {
        self.sent_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(bytes);
    }

    fn push_close(&self, code: u16, reason: &str) {
        self.closes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((code, reason.to_owned()));
    }

    fn check_send(&self) -> Result<(), SocketError> {
        self.send_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .map_or(Ok(()), Err)
    }

    fn check_close(&self) -> Result<(), SocketError> {
        self.close_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .map_or(Ok(()), Err)
    }

    fn fail_send(&self, message: &str) {
        Self::fail(&self.send_error, message);
    }

    fn fail_close(&self, message: &str) {
        Self::fail(&self.close_error, message);
    }

    fn fail(slot: &Mutex<Option<SocketError>>, message: &str) {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(SocketError {
            message: message.to_owned(),
        });
    }

    fn sent_text(&self) -> Vec<String> {
        self.sent_text
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn sent_bytes(&self) -> Vec<Bytes> {
        self.sent_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn closes(&self) -> Vec<(u16, String)> {
        self.closes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) struct FakeClient {
    events: Arc<Mutex<Vec<String>>>,
    shared: SocketShared,
    state: Mutex<ClientState>,
}

struct ClientState {
    frames: VecDeque<Result<ClientFrame, SocketError>>,
    accepts: usize,
    accept_error: Option<SocketError>,
    headers: HeaderMap,
    client_state: WebSocketState,
    application_state: WebSocketState,
}

impl ClientState {
    fn connected() -> Self {
        Self {
            frames: VecDeque::new(),
            accepts: 0,
            accept_error: None,
            headers: HeaderMap::new(),
            client_state: WebSocketState::Connected,
            application_state: WebSocketState::Connected,
        }
    }
}

impl FakeClient {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        Arc::new(Self {
            events,
            shared: SocketShared::default(),
            state: Mutex::new(ClientState::connected()),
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
        self.shared.fail_send(message);
    }

    pub(super) fn fail_close(&self, message: &str) {
        self.shared.fail_close(message);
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
        self.shared.sent_text()
    }

    pub(super) fn sent_bytes(&self) -> Vec<Bytes> {
        self.shared.sent_bytes()
    }

    pub(super) fn closes(&self) -> Vec<(u16, String)> {
        self.shared.closes()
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
        let mut state = self.lock();
        state.accepts = state.accepts.saturating_add(1);
        drop(state);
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
        self.shared.send_text(text)
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        self.shared.send_bytes(bytes)
    }

    async fn close(&self, code: u16, reason: &str) -> Result<(), SocketError> {
        self.shared.close(code, reason)?;
        self.set_states(WebSocketState::Disconnected, WebSocketState::Disconnected);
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
    events: Mutex<VecDeque<Result<UpstreamEvent, SocketError>>>,
    shared: SocketShared,
}

impl FakeUpstream {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(VecDeque::new()),
            shared: SocketShared::default(),
        })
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
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(event);
    }

    fn pop(&self) -> Option<Result<UpstreamEvent, SocketError>> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }

    pub(super) fn fail_send(&self, message: &str) {
        self.shared.fail_send(message);
    }

    pub(super) fn fail_close(&self, message: &str) {
        self.shared.fail_close(message);
    }

    pub(super) fn sent_text(&self) -> Vec<String> {
        self.shared.sent_text()
    }

    pub(super) fn sent_bytes(&self) -> Vec<Bytes> {
        self.shared.sent_bytes()
    }

    pub(super) fn closes(&self) -> usize {
        self.shared.closes().len()
    }
}

pub(super) struct SharedUpstream(Arc<FakeUpstream>);

#[async_trait]
impl UpstreamSocket for SharedUpstream {
    async fn send_text(&self, text: &str) -> Result<(), SocketError> {
        self.0.shared.send_text(text)
    }

    async fn send_bytes(&self, bytes: Bytes) -> Result<(), SocketError> {
        self.0.shared.send_bytes(bytes)
    }

    async fn recv(&self) -> Result<UpstreamEvent, SocketError> {
        match self.0.pop() {
            Some(event) => event,
            None => pending::<Result<UpstreamEvent, SocketError>>().await,
        }
    }

    async fn close(&self) -> Result<(), SocketError> {
        self.0.shared.close(0, "")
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
