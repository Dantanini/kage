//! One caller per recording. Only the authenticated server-side role supplies
//! the sender. Tool arguments never select an agent, a role or a chat.
use super::*;
use crate::bot::{
    outbound::Tg, role_resolver::resolve_role, teloxide_runner, BotServices, RoleResolution,
};
use std::io::Write;
use teloxide::{payloads::SendMessageSetters, types::ChatId};

pub(super) struct Bridge {
    bot: Tg,
    services: Arc<BotServices>,
    thread: i32,
    repo: PathBuf,
}

impl Bridge {
    pub(super) fn new(bot: Tg, services: Arc<BotServices>) -> anyhow::Result<Self> {
        let agent = services
            .agents
            .iter()
            .find(|a| a.handle.name == services.routing_config.main_agent())
            .context("找不到通話的主話題")?;
        let thread = i32::try_from(agent.thread_id)?;
        let repo = agent.handle.repo_path.clone();
        Ok(Self {
            bot,
            services,
            thread,
            repo,
        })
    }

    fn identity(&self, role: &str) -> anyhow::Result<(ChatId, i64)> {
        let spec = self.services.roles.get(role).context("未登記的來電者")?;
        let uid = spec
            .user_id
            .or_else(|| (spec.chat_id > 0).then_some(spec.chat_id))
            .filter(|id| *id > 0)
            .context("缺少來電者的 Telegram user_id")?;
        if !matches!(resolve_role(spec.chat_id,Some(uid),&self.services.roles),
            RoleResolution::Known {name,full_access:true} if name == role)
        {
            bail!("來電者身分不符")
        }
        Ok((ChatId(spec.chat_id), uid))
    }

    async fn submit(&self, role: &str, request: &str) -> anyhow::Result<()> {
        let (chat, uid) = self.identity(role)?;
        let text = format!("【通話中交辦（語音總機轉述）】\n{request}");
        // Telegram allocates the id. Reactions, edits and replies now have
        // a real anchor in the right topic, even after a restart.
        let receipt = self
            .bot
            .send_plain(chat, text.clone())
            .message_thread_id(self.thread)
            .await?;
        if receipt.id.0 <= 0 || receipt.chat.id != chat {
            bail!("沒有取得交辦訊息編號")
        }
        let msg = serde_json::from_value(json!({
            "message_id":receipt.id.0, "date":receipt.date.timestamp(),
            "message_thread_id":self.thread, "is_topic_message":true,
            "chat":receipt.chat, "from":{"id":uid,"first_name":role,"is_bot":false},
            "text":text
        }))?;
        teloxide_runner::handle_message_update(self.bot.clone(), self.services.clone(), msg)
            .await?;
        Ok(())
    }

    pub(super) async fn finish(
        &self,
        record: Record,
        seconds: u64,
        month: &str,
        budget: f64,
    ) -> anyhow::Result<()> {
        let (chat, _) = self.identity(&record.role)?;
        let data = &self.services.data_dir;
        let cost = usage::read(data, month)
            .map(|m| {
                format!(
                    "約 NT${:.2}／{:.0}",
                    m.usd * 100.0 / 3.0,
                    budget * 100.0 / 3.0
                )
            })
            .unwrap_or_else(|_| "用量暫時無法讀取".into());
        let mut summary = format!(
            "📞 通話 {:.1} 分鐘、交辦 {} 件、本月已用 {cost}",
            seconds as f64 / 60.0,
            record.handed.len()
        );
        let caller = match record.transcribe(&self.services.voice, data).await {
            Ok(s) => s,
            Err(e) => {
                warn!("voice_call: transcription: {e}");
                summary.push_str("（來電轉錄未完成）");
                "（無轉錄結果）".into()
            }
        };
        let path = record.save(&self.repo, &caller, &summary);
        if let Err(e) = &path {
            warn!("voice_call: transcript: {e}");
            summary.push_str("（逐字稿未存檔）");
        }
        if let Err(e) = crate::bot::pipeline::append_call_summary(&self.repo, &summary) {
            warn!("voice_call: log: {e}");
        }
        let notice = self
            .bot
            .send(chat, summary)
            .message_thread_id(self.thread)
            .await;
        if let Ok(path) = path {
            teloxide_runner::send_outbound_attachments(
                &self.bot,
                chat.0,
                Some(self.thread),
                None,
                &[path],
            )
            .await;
        }
        notice?;
        Ok(())
    }
}

pub(super) struct Record {
    role: String,
    start: chrono::DateTime<chrono::FixedOffset>,
    pcm: Vec<u8>,
    pub(super) answer: String,
    replies: HashMap<String, Value>,
    handed: Vec<String>,
}

impl Record {
    pub(super) fn new(role: &str) -> Self {
        Self {
            role: role.into(),
            start: chrono::Utc::now().with_timezone(&crate::cron::taipei_offset()),
            pcm: Vec::new(),
            answer: String::new(),
            replies: HashMap::new(),
            handed: vec![],
        }
    }

    pub(super) fn hear(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
        if self.pcm.len() + chunk.len() > (MAX_MINUTES_CAP as usize * 60 + 1) * 32_000 {
            bail!("超過通話錄音上限")
        }
        self.pcm.extend_from_slice(chunk);
        Ok(())
    }

    pub(super) async fn respond(&mut self, bridge: Option<&Bridge>, calls: &[Value]) -> Value {
        let mut responses = vec![];
        for call in calls {
            let id = call["id"].as_str().unwrap_or_default();
            if let Some(previous) = self.replies.get(id) {
                responses.push(previous.clone());
                continue;
            }
            let request = call
                .pointer("/args/request")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let mut response = json!({"error":"交辦失敗，請到 Telegram 確認"});
            if let Some(b) = bridge {
                if !id.is_empty()
                    && call["name"] == "hand_to_kage"
                    && !request.is_empty()
                    && request.encode_utf16().count() <= 4000
                {
                    match tokio::time::timeout(SEND_TIMEOUT, b.submit(&self.role, request)).await {
                        Ok(Ok(())) => {
                            self.handed.push(request.into());
                            response = json!({"result":"已交給 kage，結果會回 Telegram"});
                        }
                        _ => warn!("voice_call: handoff failed"),
                    }
                }
            }
            let reply = json!({"id":id,"name":call["name"],"response":response});
            self.replies.insert(id.to_owned(), reply.clone());
            responses.push(reply);
        }
        json!({"toolResponse":{"functionResponses":responses}})
    }

    async fn transcribe(
        &self,
        spec: &crate::config::schema::VoiceSpec,
        data: &Path,
    ) -> anyhow::Result<String> {
        if self.pcm.is_empty() {
            return Ok("（沒有錄音）".into());
        }
        crate::bot::voice::transcribe_pcm(spec, data, &self.pcm)
            .await
            .map_err(anyhow::Error::msg)
    }

    fn save(&self, repo: &Path, caller: &str, summary: &str) -> std::io::Result<PathBuf> {
        let dir = crate::kokoro::repo_files::memory_dir(repo).join("calls");
        std::fs::create_dir_all(&dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        writeln!(
            file,
            "# {summary}\n\n## 來電者（本機轉錄）\n\n{caller}\n\n## 總機\n\n{}\n\n## 已交辦",
            self.answer
        )?;
        for request in &self.handed {
            writeln!(file, "- {request}")?;
        }
        let stamp = self.start.format("%Y-%m-%d-%H%M");
        let path = dir.join(format!("{stamp}.md"));
        match file.persist_noclobber(&path) {
            Ok(_) => Ok(path),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let path = dir.join(format!("{stamp}-{}.md", self.start.format("%S%f")));
                e.file.persist_noclobber(&path)?;
                Ok(path)
            }
            Err(e) => Err(e.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_minute_does_not_replace_a_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let mut call = Record::new("owner");
        call.hear(&[1, 2]).unwrap();
        call.hear(&[3, 4]).unwrap();
        assert_eq!(call.pcm, [1, 2, 3, 4]);
        let first = call.save(dir.path(), "第一通", "摘要").unwrap();
        let second = call.save(dir.path(), "第二通", "摘要").unwrap();
        assert_ne!(first, second);
        for p in [&first, &second] {
            assert!(crate::kokoro::repo_files::is_pattern_record(
                &p.strip_prefix(dir.path()).unwrap().to_string_lossy()
            ));
        }
        assert!(std::fs::read_to_string(first).unwrap().contains("第一通"));
        assert!(std::fs::read_to_string(second).unwrap().contains("第二通"));
    }

    #[test]
    fn recorder_allows_up_to_its_limit() {
        let mut call = Record::new("owner");
        call.pcm.resize(28_832_000 - 2, 0);
        call.hear(&[1, 2]).unwrap();
        assert!(call.hear(&[3, 4]).is_err());
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn group_roles_require_a_positive_registered_sender() {
        let tg = Tg::new(teloxide::Bot::new("123:test"));
        let (mut services, _dir) = teloxide_runner::handler_container_tests::smoke_services(&tg);
        let svc = Arc::get_mut(&mut services).unwrap();
        for (name, chat_id, user_id) in [
            ("group", -11, None),
            ("bad", -12, Some(0)),
            ("dm", 44, None),
            ("zero", 0, None),
        ] {
            svc.roles.insert(
                name.into(),
                RoleSpec {
                    chat_id,
                    user_id,
                    full_access: true,
                    ..Default::default()
                },
            );
        }
        let bridge = Bridge {
            bot: tg,
            services,
            thread: 7,
            repo: PathBuf::new(),
        };
        for name in ["group", "bad", "zero", "smoke", "unknown"] {
            assert!(bridge.identity(name).is_err());
        }
        assert_eq!(bridge.identity("dm").unwrap(), (ChatId(44), 44));
    }
}
