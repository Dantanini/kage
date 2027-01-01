//! Track a message before enabling its buttons, including sends cancelled mid-flight.
use std::sync::Mutex;
use std::time::Duration;
use teloxide::{payloads::{SendMessageSetters, EditMessageTextSetters}, types::{ChatId, MessageId, InlineKeyboardMarkup}};
use crate::bot::outbound::Tg;

#[derive(Debug)]
pub(crate) enum DeliveryError { Permanent, RetryAfter(Duration) }
fn delivery_error(error: teloxide::RequestError) -> DeliveryError {
    use teloxide::RequestError;
    match error {
        RequestError::RetryAfter(delay) => DeliveryError::RetryAfter(delay.max(Duration::from_secs(5))),
        RequestError::MigrateToChatId(_) | RequestError::Io(_) => DeliveryError::Permanent,
        RequestError::Api(e) => {
            // teloxide retains the Telegram description, not its numeric error_code.
            let description=match e { teloxide::ApiError::Unknown(raw)=>raw, other=>other.to_string() };
            if description.starts_with("Bad Request:") || description.starts_with("Forbidden:") || description=="Unauthorized" {
                DeliveryError::Permanent
            } else { DeliveryError::RetryAfter(Duration::from_secs(5)) }
        }
        RequestError::Network(e) if e.status().is_some_and(|s|s.is_client_error() && s.as_u16()!=429) => DeliveryError::Permanent,
        RequestError::Network(_) | RequestError::InvalidJson{..} => DeliveryError::RetryAfter(Duration::from_secs(5)),
    }
}

#[derive(Default)]
struct State { ids: Vec<MessageId>, latest: Option<MessageId>, uncertain_sends: u8 }
#[derive(Default)]
pub(crate) struct ActionCards { state: Mutex<State> }
impl ActionCards {
    pub(crate) fn latest(&self) -> Option<MessageId> { self.state.lock().unwrap().latest }
    fn uncertain_send(&self) -> DeliveryError {
        let mut state=self.state.lock().unwrap();
        state.uncertain_sends=state.uncertain_sends.saturating_add(1);
        if state.uncertain_sends>=3 { DeliveryError::Permanent }
        else { DeliveryError::RetryAfter(Duration::from_secs(5)) }
    }
    pub(crate) async fn send(&self, bot: &Tg, chat: i64, thread: Option<i32>, text: String,
        keyboard: InlineKeyboardMarkup, silent: bool) -> Option<MessageId> {
        self.send_checked(bot,chat,thread,text,keyboard,silent).await.ok()
    }
    pub(crate) async fn send_checked(&self, bot: &Tg, chat: i64, thread: Option<i32>, text: String,
        keyboard: InlineKeyboardMarkup, silent: bool) -> Result<MessageId,DeliveryError> {
        // This counter belongs to the whole turn/request, not each refresh cycle.
        if self.state.lock().unwrap().uncertain_sends>=3 { return Err(DeliveryError::Permanent); }
        // An uncertain send can leave text on Telegram, but never an unknown active keyboard.
        let mut req=bot.send(ChatId(chat),format!("{text}\n\n（此卡未顯示按鈕時，尚未生效。）")).disable_notification(silent);
        if let Some(t)=thread { req=req.message_thread_id(t); }
        let m=match tokio::time::timeout(Duration::from_secs(5),req).await {
            Err(_) => return Err(self.uncertain_send()),
            Ok(Err(error @ (teloxide::RequestError::Network(_) | teloxide::RequestError::InvalidJson{..}))) => {
                let classified=delivery_error(error);
                if matches!(classified,DeliveryError::Permanent) { return Err(classified); }
                return Err(self.uncertain_send());
            },
            Ok(Err(error)) => return Err(delivery_error(error)),
            Ok(Ok(message)) => message,
        };
        self.state.lock().unwrap().ids.push(m.id);
        tokio::time::timeout(Duration::from_secs(5),bot.edit(ChatId(chat),m.id,text).reply_markup(keyboard)).await.map_err(|_|DeliveryError::RetryAfter(Duration::from_secs(5)))?.map_err(delivery_error)?;
        self.state.lock().unwrap().latest=Some(m.id);
        Ok(m.id)
    }
    pub(crate) async fn remove_except(&self, bot: &Tg, chat: i64, keep: Option<MessageId>) {
        let ids=self.state.lock().unwrap().ids.clone();
        // One total budget, independent of how long the approval was pending.
        let _=tokio::time::timeout(Duration::from_secs(5),async {
            for id in ids.into_iter().filter(|id| Some(*id)!=keep) {
                if bot.delete(ChatId(chat),id).await.is_ok() {
                    self.state.lock().unwrap().ids.retain(|v| *v!=id);
                }
            }
        }).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::TcpListener,sync::oneshot};
    pub(crate) async fn request(listener: &TcpListener) -> (tokio::net::TcpStream,serde_json::Value) {
        let (mut s,_)=listener.accept().await.unwrap(); let mut bytes=Vec::new();
        loop {
            let mut b=[0;2048];let n=s.read(&mut b).await.unwrap();assert!(n>0);bytes.extend_from_slice(&b[..n]);
            if let Some(at)=bytes.windows(4).position(|v|v==b"\r\n\r\n") {
                let headers=String::from_utf8_lossy(&bytes[..at]).to_lowercase();
                let len:usize=headers.lines().find_map(|v|v.strip_prefix("content-length:")).unwrap().trim().parse().unwrap();
                if bytes.len()>=at+4+len { return (s,serde_json::from_slice(&bytes[at+4..at+4+len]).unwrap()); }
            }
        }
    }
    pub(crate) async fn respond(mut s:tokio::net::TcpStream,body:&str) {
        let reply=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
        let _=s.write_all(reply.as_bytes()).await;
    }
    async fn activation_lifecycle(cancel: bool) {
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let (editing,seen)=oneshot::channel();let (release,wait)=oneshot::channel();
        let server=tokio::spawn(async move {
            let (s,create)=request(&listener).await;
            assert!(create.get("reply_markup").is_none(),"unknown delivery must have no live buttons");
            let message=r#"{"ok":true,"result":{"message_id":41,"date":1,"chat":{"id":-123,"type":"supergroup","title":"test"},"text":"card"}}"#;
            respond(s,message).await;
            let (s,edit)=request(&listener).await;
            assert_eq!(edit["message_id"],41);assert!(!edit["reply_markup"]["inline_keyboard"].as_array().unwrap().is_empty());
            editing.send(()).unwrap();wait.await.unwrap();respond(s,message).await;
            let (s,delete)=request(&listener).await;assert_eq!(delete["message_id"],41);
            respond(s,r#"{"ok":true,"result":true}"#).await;
        });
        let cards=ActionCards::default();
        {
            let send=cards.send(&bot,-123,Some(2),"test".into(),InlineKeyboardMarkup::new(vec![vec![teloxide::types::InlineKeyboardButton::callback("yes","yes")]]),true);
            tokio::pin!(send);
            tokio::select! { _=&mut send=>panic!("activation must still be pending"), result=tokio::time::timeout(Duration::from_secs(2),seen)=>result.unwrap().unwrap() }
            assert_eq!(cards.state.lock().unwrap().ids,vec![MessageId(41)]);
            assert_eq!(cards.latest(),None);
            release.send(()).unwrap();
            if !cancel {
                assert_eq!(send.await,Some(MessageId(41)));
                assert_eq!(cards.latest(),Some(MessageId(41)));
            }
        } // Simulate decision/turn completion dropping an in-flight activation.
        cards.remove_except(&bot,-123,None).await;
        tokio::time::timeout(Duration::from_secs(2),server).await.unwrap().unwrap();
        assert!(cards.state.lock().unwrap().ids.is_empty());
    }
    #[tokio::test]
    async fn cancelled_activation_is_tracked_and_removed_without_an_unknown_keyboard() { activation_lifecycle(true).await; }
    #[tokio::test]
    async fn successful_activation_sets_latest_and_is_removed() { activation_lifecycle(false).await; }

    #[tokio::test]
    async fn uncertain_delivery_cannot_generate_unbounded_duplicate_cards() {
        let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bot=Tg::new(teloxide::Bot::new("123:test").set_api_url(format!("http://{}",listener.local_addr().unwrap()).parse().unwrap()));
        let server=tokio::spawn(async move {
            for _ in 0..3 {
                let (s,body)=request(&listener).await;
                assert!(body.get("reply_markup").is_none());
                // The request arrived, but its response cannot identify the message.
                respond(s,"not valid JSON").await;
            }
            assert!(tokio::time::timeout(Duration::from_millis(150),listener.accept()).await.is_err());
        });
        let cards=ActionCards::default();
        for attempt in 1..=4 {
            let result=cards.send_checked(&bot,-123,Some(2),"test".into(),InlineKeyboardMarkup::new(Vec::<Vec<teloxide::types::InlineKeyboardButton>>::new()),true).await;
            if attempt<3 { assert!(matches!(result,Err(DeliveryError::RetryAfter(_)))); }
            else { assert!(matches!(result,Err(DeliveryError::Permanent)),"uncertain send {attempt} must retire retries"); }
        }
        server.await.unwrap();
    }

}
