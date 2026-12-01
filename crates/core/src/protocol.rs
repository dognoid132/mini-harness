#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(pub u64);

pub enum ClientOp {
    Ask { prompt: String },
    Shutdown,
}

pub enum Event {
    InputReceived,
    TaskStarted,
    TaskFinished { result: Result<String, String> },
}
