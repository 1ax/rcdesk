//! AD-4 (D94): окно «Разрешить подключение?» на хосте. Платформенный вопрос
//! подменён фейком через `HostContext::consent`.

use super::*;
use crate::consent::{ConsentAnswer, ConsentGate};
use std::sync::atomic::AtomicUsize;

/// Контекст, у которого вопрос всегда отвечает `answer`; счётчик -- сколько
/// раз спросили.
fn ctx_answering(answer: ConsentAnswer) -> (HostContext, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let mut ctx = test_ctx();
    ctx.consent = ConsentGate::with_ask(Arc::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        answer
    }));
    (ctx, asked)
}

struct Rig {
    out_tx: mpsc::UnboundedSender<SignalMessage>,
    out_rx: mpsc::UnboundedReceiver<SignalMessage>,
    event_tx: mpsc::Sender<SessionEvent>,
    event_rx: mpsc::Receiver<SessionEvent>,
    status_tx: watch::Sender<AgentStatus>,
    active: Option<ActiveSession>,
    current_session_id: Option<String>,
    pending_auth: Option<PendingAuth>,
}

impl Rig {
    fn new() -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel::<SignalMessage>();
        let (event_tx, event_rx) = mpsc::channel(64);
        let (status_tx, _status_rx) = watch::channel(AgentStatus::Connecting);
        Self {
            out_tx,
            out_rx,
            event_tx,
            event_rx,
            status_tx,
            active: None,
            current_session_id: None,
            pending_auth: None,
        }
    }

    async fn signal(&mut self, ctx: &HostContext, msg: SignalMessage) {
        handle_signal_message(
            msg,
            ctx,
            &[],
            "111111",
            &self.status_tx,
            &self.out_tx,
            self.event_tx.clone(),
            &mut self.active,
            &mut self.current_session_id,
            &mut self.pending_auth,
            &mut 0,
            &mut None,
        )
        .await;
    }

    async fn peer_joined(&mut self, ctx: &HostContext, session_id: &str, consent: Option<&str>) {
        self.signal(
            ctx,
            SignalMessage::PeerJoined {
                session_id: session_id.to_string(),
                ice_servers: vec![],
                view_only: false,
                consent_from: consent.map(str::to_string),
            },
        )
        .await;
    }

    async fn next_event(&mut self) -> SessionEvent {
        tokio::time::timeout(Duration::from_secs(5), self.event_rx.recv())
            .await
            .expect("event in time")
            .expect("event channel open")
    }

    /// Ждёт следующее событие сеанса и отдаёт его обработчику.
    async fn deliver_next_event(&mut self, ctx: &HostContext) {
        let event = self.next_event().await;
        self.deliver(ctx, event).await;
    }

    async fn deliver(&mut self, ctx: &HostContext, event: SessionEvent) {
        handle_session_event(
            event,
            ctx,
            "111111",
            &self.status_tx,
            &self.out_tx,
            &self.event_tx,
            &mut self.active,
            &mut self.current_session_id,
            &mut self.pending_auth,
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn declined_sends_bye_with_consent_declined() {
    let (ctx, asked) = ctx_answering(ConsentAnswer::Declined);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    assert!(rig.pending_auth.is_some());
    assert!(rig.active.is_none());
    rig.deliver_next_event(&ctx).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(rig.pending_auth.is_none());
    assert!(rig.active.is_none());
    assert_eq!(
        rig.out_rx.try_recv().unwrap(),
        SignalMessage::Bye {
            session_id: "sess-1".to_string(),
            reason: Some(proto::signal::ByeReason::ConsentDeclined),
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_sends_bye_with_consent_timeout() {
    let (ctx, _asked) = ctx_answering(ConsentAnswer::TimedOut);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    rig.deliver_next_event(&ctx).await;
    assert_eq!(
        rig.out_rx.try_recv().unwrap(),
        SignalMessage::Bye {
            session_id: "sess-1".to_string(),
            reason: Some(proto::signal::ByeReason::ConsentTimeout),
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn allowed_starts_the_usual_session() {
    let (ctx, _asked) = ctx_answering(ConsentAnswer::Allowed);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    assert!(rig.active.is_none(), "nothing starts before the answer");
    rig.deliver_next_event(&ctx).await;
    assert!(rig.active.is_some());
    assert_eq!(rig.current_session_id.as_deref(), Some("sess-1"));
    assert!(matches!(
        rig.out_rx.try_recv().unwrap(),
        SignalMessage::Offer { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_there_lets_the_session_in() {
    let (ctx, _asked) = ctx_answering(ConsentAnswer::NobodyThere);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    rig.deliver_next_event(&ctx).await;
    assert!(rig.active.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_consent_from_nothing_is_asked() {
    let (ctx, asked) = ctx_answering(ConsentAnswer::Declined);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", None).await;
    assert!(rig.active.is_some());
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_name_reconnecting_is_not_asked_again() {
    let (ctx, asked) = ctx_answering(ConsentAnswer::Allowed);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    rig.deliver_next_event(&ctx).await;
    assert!(rig.active.is_some());
    // Браузер восстановил сеанс: тот же человек, прежний сеанс ещё идёт.
    rig.peer_joined(&ctx, "sess-2", Some("Иван")).await;
    assert_eq!(rig.current_session_id.as_deref(), Some("sess-2"));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // Другой человек -- спрашиваем, а текущий сеанс пока не трогаем.
    rig.peer_joined(&ctx, "sess-3", Some("Пётр")).await;
    assert_eq!(rig.current_session_id.as_deref(), Some("sess-2"));
    assert!(rig.pending_auth.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_peer_joined_cancels_the_pending_question() {
    let (ctx, _asked) = ctx_answering(ConsentAnswer::Declined);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    let stale = rig.next_event().await;
    // Пока ответ «в пути», приходит новый PeerJoined без вопроса.
    rig.peer_joined(&ctx, "sess-2", None).await;
    assert!(rig.active.is_some());
    while rig.out_rx.try_recv().is_ok() {}
    rig.deliver(&ctx, stale).await;
    assert!(
        rig.out_rx.try_recv().is_err(),
        "stale answer must be ignored"
    );
    assert_eq!(rig.current_session_id.as_deref(), Some("sess-2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn bye_from_the_client_cancels_the_pending_question() {
    let (ctx, _asked) = ctx_answering(ConsentAnswer::Allowed);
    let mut rig = Rig::new();
    rig.peer_joined(&ctx, "sess-1", Some("Иван")).await;
    let answer = rig.next_event().await;
    rig.signal(
        &ctx,
        SignalMessage::Bye {
            session_id: "sess-1".to_string(),
            reason: None,
        },
    )
    .await;
    assert!(rig.pending_auth.is_none());
    rig.deliver(&ctx, answer).await;
    assert!(
        rig.active.is_none(),
        "answer after Bye must not start a session"
    );
}
