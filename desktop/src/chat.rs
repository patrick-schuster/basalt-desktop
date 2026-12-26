use crate::{groups::Live, state::*};
use serde_json::{Value as V, json};

#[derive(Default)]
pub struct Conversation {
    pub id: String,
    pub picked: String,
    pub title: String,
    pub folder: V,
    pub turns: Vec<V>,
    pub streaming: bool,
    pub queued: Option<V>,
    pub files: Vec<V>,
    pub reading_files: usize,
    pub edit: Option<usize>,
    pub approval: crate::approvals::Approval,
    pub generation: u64,
    /// The number of the last Agent event this conversation holds (the Agent numbers each chat's events).
    pub seq: u64,
    pub answering: bool,
    pub opened_files: std::collections::HashSet<String>,
}
/// A chat being read from the Agent. Its events wait here until the read says which of them it already holds.
pub struct Opening {
    id: String,
    /// Another chat opens (its screen replaces the open one) rather than the open chat being read again.
    fresh: bool,
    ticket: u64,
    events: Vec<V>,
}
impl Opening {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}
/// A message of a chat that is no longer open.
pub struct Deferred {
    body: V,
    picked: String,
    /// It goes out when the chat's reply ends; otherwise it comes back as a draft when the chat is opened.
    waiting: bool,
}
pub fn edit_key(salty: bool) -> &'static str {
    if salty { "edit-salty" } else { "edit-message" }
}
pub fn held(turns: &[V]) -> Vec<&V> {
    turns
        .iter()
        .flat_map(|t| std::iter::once(t).chain(list(&t["steps"]).iter().map(|step| &step["res"])))
        .filter(|t| t["role"] == "tool" && t["pending"].is_object() && t["decided"].is_null())
        .map(|t| &t["pending"])
        .collect()
}
pub(crate) fn patch(turns: &mut Vec<V>, event: &V) -> bool {
    let (Some(from), Some(len), Some(values)) =
        (event["from"].as_u64(), event["len"].as_u64(), event["turns"].as_array())
    else {
        return false;
    };
    let (from, len) = (from as usize, len as usize);
    if from > turns.len() || from + values.len() != len {
        return false;
    }
    turns.truncate(from);
    turns.extend_from_slice(values);
    true
}
impl State {
    pub fn open_chat_menu(&mut self, id: &str) {
        let Some(chat) = list(&self.chats).iter().find(|c| c["id"] == id) else { return };
        self.cache.insert("selected-chat".into(), chat.clone());
        self.menu = false;
        self.modal = Some("chat-options".into());
    }
    pub fn chat_action(&mut self, delete: bool) {
        if self.modal.as_deref() != Some("chat-options") {
            return;
        }
        self.modal = Some(if delete { "delete-chat" } else { "rename-chat" }.into());
        if !delete {
            let name = text(&self.data("selected-chat")["title"]).to_owned();
            self.fields.insert("rename", name);
            self.focus = Some("rename");
        }
    }
    pub fn confirm_chat_action(&mut self) {
        let id = text(&self.data("selected-chat")["id"]).to_owned();
        if id.is_empty() {
            return;
        }
        let route = format!("/a/v1/chats/{}", encode(&id));
        let title = self.field("rename").trim().to_owned();
        let delete = match self.modal.as_deref() {
            Some("delete-chat") => true,
            Some("rename-chat") if !title.is_empty() => false,
            _ => return,
        };
        self.modal = None;
        let args = if delete { json!(["DELETE", route]) } else { json!(["PATCH",route,{"title":title}]) };
        self.call("agent:request", args, move |s, _| {
            if delete {
                s.forget_chats(|c| c == id);
            } else if s.chat.id == id {
                s.chat.title = title;
            }
            s.load_chats()
        });
    }
    pub fn load_chats(&mut self) {
        self.get("/a/v1/chats", |s, v| s.set_chats(v["chats"].clone()));
        self.load_folders();
    }
    /// Give the open chat, which has none, the folder at `path`.
    pub fn move_to_folder(&mut self, path: String) {
        let generation = self.chat.generation;
        self.post("/a/v1/folders", json!({"path":path}), move |s, v| {
            if s.chat.generation != generation {
                return;
            }
            let apply = move |s: &mut State, _: V| {
                if s.chat.generation != generation {
                    return;
                }
                if s.chat.folder["id"] != v["id"] {
                    s.reset_project();
                }
                s.chat.folder = v;
                s.focus = Some("message");
                s.load_chats();
                s.refresh_panel();
            };
            if !s.chat.id.is_empty() {
                s.call(
                    "agent:request",
                    json!(["PATCH",format!("/a/v1/chats/{}",encode(&s.chat.id)),{"folder":{"path":path}}]),
                    apply,
                );
            } else {
                apply(s, V::Null);
            }
        });
    }
    pub(crate) fn clear_chat(&mut self) {
        self.chat = Conversation { generation: self.chat.generation + 1, ..Default::default() };
        self.fields.remove("message");
        self.fields.remove("edit-message");
        self.cache.retain(|key, _| !key.starts_with("work/false/") && !key.starts_with("thought/false/"));
        self.reset_project();
    }
    /// Show a chat. The one that was open keeps running (and keeps its queued message) in the Agent: only Stop, deleting
    /// it, or quitting ends a reply.
    pub fn open_chat(&mut self, id: String) {
        let read = !id.is_empty() && self.chat.id != id;
        if read && self.page != Page::Chat {
            // the page before stays until the chat is read: the chat open so far would show for a moment
            self.menu = false;
            self.modal = None;
        } else {
            self.go(Page::Chat);
        }
        if read {
            self.read_chat(id, true);
            return;
        }
        self.opening = None;
        if id.is_empty() {
            self.new_chat();
        }
    }
    /// The open chat is left: a message that waits for its reply to end goes on waiting there.
    pub(crate) fn leave(&mut self) {
        let c = &mut self.chat;
        if c.id.is_empty() {
            return;
        }
        if let Some(body) = c.queued.take() {
            let parked = Deferred { body, picked: c.picked.clone(), waiting: c.streaming };
            self.deferred.insert(std::mem::take(&mut c.id), parked);
        }
    }
    /// Read chat `id` from the Agent, and make it the open one (`fresh`) or refresh it in place. The Agent numbers a
    /// chat's events and its answer says the number its state includes: the events that arrive meanwhile wait, and
    /// those numbered above the answer's are applied after it, in order. Nothing is lost, and nothing is applied twice.
    fn read_chat(&mut self, id: String, fresh: bool) {
        self.opened += 1;
        let ticket = self.opened;
        self.opening = Some(Opening { id: id.clone(), fresh, ticket, events: vec![] });
        let route = format!("/a/v1/chats/{}", encode(&id));
        let page = self.page;
        self.request("agent:request", json!(["GET", route]), move |s, r| {
            if s.opening.as_ref().is_none_or(|o| o.ticket != ticket) {
                return;
            }
            let events = s.opening.take().map(|o| o.events).unwrap_or_default();
            let v = match r {
                Ok(v) => v,
                Err(e) => {
                    s.error = e;
                    return;
                }
            };
            if fresh {
                s.leave();
                s.clear_chat();
                // not when another page was opened meanwhile
                if s.page == page && page != Page::Chat {
                    s.go(Page::Chat);
                }
            } else if s.chat.id != id {
                return;
            }
            s.chat.id = id.clone();
            s.chat.title = text(&v["title"]).into();
            s.chat.folder = v["folder"].clone();
            s.chat.turns = list(&v["turns"]).to_vec();
            s.chat.streaming = v["streaming"] == true;
            s.chat.seq = v["seq"].as_u64().unwrap_or_default();
            s.sync_approval(false);
            if let Some(p) = s.deferred.remove(&id) {
                s.chat.queued = Some(p.body);
                if !s.chat.streaming || !p.waiting {
                    s.restore_queue(false);
                }
            }
            if fresh {
                s.unfold_for(&s.chat.folder.clone());
                s.refresh_panel();
                s.focus = Some("message");
            }
            for event in events {
                s.agent_event(&event);
            }
        });
    }
    /// The Agent's events have a new connection or missed some: what the screen shows is read again.
    fn resync(&mut self) {
        self.live.clear();
        for p in self.deferred.values_mut() {
            p.waiting = false;
        }
        self.load_chats();
        if let Some(o) = self.opening.take() {
            self.read_chat(o.id, o.fresh);
        } else if !self.chat.id.is_empty() {
            self.read_chat(self.chat.id.clone(), false);
        }
        if self.salty.streaming && !self.salty.id.is_empty() {
            let id = self.salty.id.clone();
            self.request("agent:request", json!(["GET", format!("/a/v1/chats/{}", encode(&id))]), move |s, r| {
                let gone = r.map_or(true, |v| v["streaming"] != true);
                if s.salty.id == id && gone {
                    s.salty.streaming = false;
                    s.restore_queue(true);
                }
            });
        }
    }
    /// Whether a reply runs in any chat the Agent knows, the open ones included.
    pub fn replies_running(&self) -> bool {
        self.live.values().any(|l| l.running)
    }
    /// Every numbered event says how its chat stands after it.
    fn note_event(&mut self, id: &str, v: &V) {
        let (running, waiting) = (v["streaming"] == true, v["waiting"] == true);
        let known = self.live.get(id).map(|l| l.seq);
        match (known, v["seq"].as_u64()) {
            (Some(old), Some(n)) if n <= old => {}
            (old, n) => {
                self.live.insert(id.into(), Live { seq: n.or(old).unwrap_or_default(), running, waiting });
            }
        }
    }
    /// Take the numbers of the chats the Agent lists (the open ones have them) as they are: a state newer than the
    /// one already known wins.
    pub(crate) fn merge_listed(&mut self, chats: &V) {
        for c in list(chats) {
            let Some(seq) = c["seq"].as_u64() else { continue };
            let id = text(&c["id"]);
            if self.live.get(id).is_none_or(|l| seq > l.seq) {
                let live = Live { seq, running: c["streaming"] == true, waiting: c["waiting"] == true };
                self.live.insert(id.into(), live);
            }
        }
    }
    pub fn conv(&self, salty: bool) -> &Conversation {
        if salty { &self.salty } else { &self.chat }
    }
    pub(crate) fn conv_mut(&mut self, salty: bool) -> &mut Conversation {
        if salty { &mut self.salty } else { &mut self.chat }
    }
    pub fn begin_edit(&mut self, salty: bool, i: usize) {
        let c = self.conv(salty);
        if c.streaming || c.queued.is_some() {
            return;
        }
        let Some(t) = c.turns.get(i).filter(|t| t["role"] == "user") else { return };
        self.fields.insert(edit_key(salty), text(&t["content"]).into());
        self.conv_mut(salty).edit = Some(i);
        self.focus = Some(edit_key(salty));
    }
    pub fn cancel_edit(&mut self, salty: bool) {
        self.conv_mut(salty).edit = None;
        self.fields.remove(edit_key(salty));
        self.focus = Some(if salty { "salty" } else { "message" });
    }
    pub fn can_edit_send(&self, salty: bool) -> bool {
        let c = self.conv(salty);
        let Some(t) = c.edit.and_then(|i| c.turns.get(i)) else { return false };
        let prompt = self.field(edit_key(salty)).trim();
        !c.streaming
            && c.queued.is_none()
            && t["role"] == "user"
            && prompt != text(&t["content"]).trim()
            && (!prompt.is_empty() || !list(&t["files"]).is_empty())
    }
    pub fn submit_edit(&mut self, salty: bool) {
        if self.can_edit_send(salty) {
            self.enqueue(salty, self.field(edit_key(salty)).trim().into(), self.conv(salty).edit);
        }
    }
    pub fn regenerate(&mut self, salty: bool, i: usize) {
        let c = self.conv(salty);
        if c.streaming || c.turns.get(i).is_none_or(|t| t["role"] != "assistant") {
            return;
        }
        if let Some(u) = c.turns[..i].iter().rposition(|t| t["role"] == "user") {
            self.enqueue(salty, text(&c.turns[u]["content"]).into(), Some(u));
        }
    }
    pub fn remove_draft_file(&mut self, salty: bool, i: usize) {
        let files = &mut self.conv_mut(salty).files;
        if i < files.len() {
            files.remove(i);
        }
    }
    pub fn send(&mut self, salty: bool) {
        if self.conv(salty).reading_files > 0 {
            return;
        }
        let key = if salty { "salty" } else { "message" };
        self.enqueue(salty, self.field(key).trim().into(), None);
    }
    fn enqueue(&mut self, salty: bool, prompt: String, from: Option<usize>) {
        let c = self.conv(salty);
        let files = match from {
            Some(i) => list(&c.turns[i]["files"]),
            None => &c.files,
        };
        if (prompt.is_empty() && files.is_empty()) || (!salty && c.folder.is_null()) || !held(&c.turns).is_empty() {
            return;
        }
        if c.queued.is_some() {
            self.error = "There is already a message waiting.".into();
            return;
        }
        let mut body = json!({"text":prompt,"files":files,"agent":if salty{"salty"}else{"work"},
            "mode":if !salty&&self.field("mode")=="auto"{"auto"}else{"ask"},
            "tz_min":-chrono::Local::now().offset().local_minus_utc()/60});
        if let Some(i) = from {
            body["from"] = json!(i)
        }
        let model = if salty { self.model() } else { self.chat_model() };
        if model.is_empty() && !self.model_coming() {
            self.error = "Choose a model in Models or start the engine before sending.".into();
            return;
        }
        if files.iter().any(|f| f["image"].is_string()) && self.model_images(model) == Some(false) {
            self.error = self.no_images(model);
            return;
        }
        if from.is_none() {
            self.fields.remove(if salty { "salty" } else { "message" });
            self.conv_mut(salty).files.clear();
        }
        if self.conv(salty).edit.is_some() {
            self.cancel_edit(salty);
        }
        self.conv_mut(salty).queued = Some(body);
        self.send_queued();
    }
    pub fn send_queued(&mut self) {
        for salty in [false, true] {
            if (if salty { self.model() } else { self.chat_model() }).is_empty() {
                continue;
            }
            let c = self.conv_mut(salty);
            if c.streaming || c.queued.is_none() {
                continue;
            }
            c.streaming = true;
            let generation = c.generation;
            if c.id.is_empty() {
                let body = if salty { json!({"ephemeral":true}) } else { json!({"folder":c.folder}) };
                // the message goes on when another chat is opened before this one exists
                let leaving = c.queued.clone().map(|body| (body, c.picked.clone()));
                self.request("agent:request", json!(["POST", "/a/v1/chats", body]), move |s, r| {
                    if s.conv(salty).generation != generation {
                        match r {
                            Ok(v) if salty => s.discard_salty(text(&v["id"])),
                            Ok(v) => {
                                if let Some((body, picked)) = leaving {
                                    s.send_unopened(text(&v["id"]).into(), picked, body);
                                }
                            }
                            Err(e) if !salty => s.error = e,
                            Err(_) => {}
                        }
                        return;
                    }
                    match r {
                        Ok(v) => {
                            s.conv_mut(salty).id = text(&v["id"]).into();
                            s.conv_mut(salty).seq = v["seq"].as_u64().unwrap_or_default();
                            if !salty {
                                s.unfold_for(&s.chat.folder.clone());
                            }
                            s.transmit(salty);
                        }
                        Err(e) => s.unsent(salty, e),
                    }
                });
            } else {
                self.transmit(salty)
            }
        }
    }
    fn unsent(&mut self, salty: bool, error: String) {
        self.error = error;
        self.conv_mut(salty).streaming = false;
        self.restore_queue(salty);
    }
    pub fn restore_queue(&mut self, salty: bool) {
        let key = if salty { "salty" } else { "message" };
        if let Some(i) = self.conv(salty).queued.as_ref().and_then(|v| v["from"].as_u64()) {
            let v = self.conv_mut(salty).queued.take().unwrap();
            self.begin_edit(salty, i as usize);
            if self.conv(salty).edit.is_some() {
                self.fields.insert(edit_key(salty), text(&v["text"]).into());
            }
            return;
        }
        if let Some(v) = self.conv_mut(salty).queued.take() {
            let draft = [text(&v["text"]), self.field(key)]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            self.fields.insert(key, draft);
            self.conv_mut(salty).files.splice(..0, list(&v["files"]).iter().cloned());
        }
    }
    fn transmit(&mut self, salty: bool) {
        let c = self.conv_mut(salty);
        let id = c.id.clone();
        let Some(mut body) = c.queued.take() else {
            c.streaming = false;
            return;
        };
        let model = if salty { self.model() } else { self.chat_model() };
        if model.is_empty() {
            self.conv_mut(salty).queued = Some(body);
            self.conv_mut(salty).streaming = false;
            return;
        }
        let vision = self.model_images(model).unwrap_or_default();
        if !vision && list(&body["files"]).iter().any(|f| f["image"].is_string()) {
            let error = self.no_images(model);
            self.conv_mut(salty).queued = Some(body);
            self.unsent(salty, error);
            return;
        }
        self.complete(salty, model.to_owned(), vision, &mut body);
        let picked = self.conv(salty).picked.clone();
        let args = json!(["POST", format!("/a/v1/chats/{id}/send"), body, true]);
        self.request("agent:request", args, move |s, r| {
            let Err(e) = r else {
                // the chat is the newest of its project now
                return if !salty {
                    s.load_chats()
                };
            };
            if s.conv(salty).id == id {
                s.conv_mut(salty).queued = Some(body);
                s.unsent(salty, e)
            } else if !salty {
                // another chat is open now: the message waits to be opened again
                s.error = e;
                s.deferred.insert(id, Deferred { body, picked, waiting: false });
            }
        });
    }
    /// What the Agent needs to run the question besides the question: the model and how it is asked.
    fn complete(&self, salty: bool, model: String, vision: bool, body: &mut V) {
        body["model"] = json!(model);
        if !salty && let Some(think) = self.think_value() {
            body["think"] = think;
        }
        body["max_context"] = json!(self.frame["engine"]["max_context"].as_u64().unwrap_or_default());
        body["vision"] = json!(vision);
    }
    /// Send a question in a chat that is not the open one (it was left while its first message was being created).
    fn send_unopened(&mut self, id: String, picked: String, mut body: V) {
        let model = self.model_of(&picked).to_owned();
        let vision = self.model_images(&model).unwrap_or_default();
        let error = if model.is_empty() && !self.model_coming() {
            "Choose a model in Models or start the engine before sending.".into()
        } else if !vision && list(&body["files"]).iter().any(|f| f["image"].is_string()) {
            self.no_images(&model)
        } else {
            String::new()
        };
        if !error.is_empty() {
            self.error = error;
            self.deferred.insert(id, Deferred { body, picked, waiting: false });
            return;
        }
        self.complete(false, model, vision, &mut body);
        let args = json!(["POST", format!("/a/v1/chats/{id}/send"), body, true]);
        self.request("agent:request", args, move |s, r| {
            let Err(e) = r else { return s.load_chats() };
            if s.chat.id == id {
                s.chat.queued = Some(body);
                s.unsent(false, e)
            } else {
                s.error = e;
                s.deferred.insert(id, Deferred { body, picked, waiting: false });
            }
        });
    }
    pub fn answer_now(&mut self) {
        if self.chat.answering || !self.chat.streaming || self.chat.id.is_empty() {
            return;
        }
        let generation = self.chat.generation;
        self.chat.answering = true;
        let path = format!("/a/v1/chats/{}/answer_now", encode(&self.chat.id));
        self.request("agent:request", json!(["POST", path, {}]), move |s, result| {
            if s.chat.generation == generation
                && let Err(error) = result
            {
                s.chat.answering = false;
                s.error = error;
            }
        });
    }
    pub fn stop(&mut self, salty: bool) {
        let id = &self.conv(salty).id;
        if !id.is_empty() {
            self.post(&format!("/a/v1/chats/{id}/stop"), json!({}), |_, _| {})
        }
    }
    fn follow_writes(&mut self, from: usize) {
        let c = &mut self.chat;
        let mut last = None;
        for t in c.turns.iter().skip(from) {
            let id = text(&t["tool_call_id"]);
            let path = text(&t["edit"]["path"]);
            if t["role"] == "tool"
                && !id.is_empty()
                && !path.is_empty()
                && t["decided"] != "denied"
                && !text(&t["content"]).starts_with("Error")
                && c.opened_files.insert(id.into())
            {
                last = Some(path.to_owned());
            }
        }
        if let Some(path) = last
            && self.page == Page::Chat
            && matches!(self.panel, Panel::Closed | Panel::Files)
        {
            self.panel = Panel::Files;
            self.open_file(path);
        }
    }
    pub fn agent_event(&mut self, v: &V) {
        let kind = text(&v["type"]);
        match kind {
            "folders" => return self.load_chats(),
            "resync" => return self.resync(),
            _ => {}
        }
        let id = text(&v["chat"]);
        if id.is_empty() {
            return;
        }
        if id == self.setup.demo.id {
            self.demo_event(v);
            return;
        }
        if id == self.salty.id {
            self.conversation_event(true, v);
            return;
        }
        if v["streaming"].is_boolean() {
            self.note_event(id, v);
        }
        if let Some(opening) = self.opening.as_mut().filter(|o| o.id == id) {
            opening.events.push(v.clone());
        } else if self.chat.id == id {
            // The Agent numbers a chat's events: one already held is dropped, a missing one means this chat is read again.
            let seq = v["seq"].as_u64();
            if let Some(n) = seq {
                if n <= self.chat.seq {
                    return;
                }
                if n != self.chat.seq + 1 {
                    self.read_chat(id.to_owned(), false);
                    return;
                }
                self.chat.seq = n;
            }
            self.conversation_event(false, v);
        } else {
            self.unopened_event(id, v);
        }
    }
    /// An event of a chat that is not open: the sidebar follows it, and a message that waited for the end of its reply
    /// goes out. The chat itself is read when it is opened.
    fn unopened_event(&mut self, id: &str, v: &V) {
        match text(&v["type"]) {
            "status" if v["streaming"] != true => {
                self.load_chats();
                if let Some(held) = self.deferred.remove(id) {
                    if v["stopped"] == true {
                        self.deferred.insert(id.into(), Deferred { waiting: false, ..held });
                    } else {
                        self.send_unopened(id.into(), held.picked, held.body);
                    }
                }
            }
            "title" => self.load_chats(),
            _ => {}
        }
    }
    fn conversation_event(&mut self, salty: bool, v: &V) {
        let kind = text(&v["type"]);
        let id = text(&v["chat"]);
        let c = self.conv_mut(salty);
        match kind {
            "turns" => {
                if !patch(&mut c.turns, v) {
                    if salty {
                        self.get(&format!("/a/v1/chats/{id}"), move |s, v| {
                            if s.salty.id == v["id"] {
                                s.salty.turns = list(&v["turns"]).to_vec();
                                s.sync_approval(true)
                            }
                        });
                    } else {
                        self.read_chat(id.to_owned(), false);
                    }
                } else {
                    self.sync_approval(salty);
                    if !salty {
                        self.follow_writes(v["from"].as_u64().unwrap_or_default() as usize);
                    }
                }
            }
            "status" => {
                let was = c.streaming;
                c.streaming = v["streaming"] == true;
                if was && !c.streaming {
                    c.answering = false;
                    if v["stopped"] == true {
                        self.restore_queue(salty);
                    }
                    self.load_chats();
                    if self.panel != Panel::Salty {
                        self.refresh_panel();
                    }
                    self.send_queued()
                }
            }
            "title" => {
                c.title = text(&v["title"]).into();
                self.load_chats()
            }
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_reply_restores_queue_ahead_of_the_new_draft() {
        let mut s = State::default();
        s.chat.id = "c".into();
        s.chat.streaming = true;
        s.chat.queued = Some(json!({"text":"queued","files":[{"name":"old"}]}));
        s.chat.files.push(json!({"name":"new"}));
        s.fields.insert("message", "draft".into());
        s.agent_event(&json!({"type":"status","chat":"c","streaming":false,"stopped":true}));
        assert_eq!(s.field("message"), "queued\ndraft");
        assert_eq!(s.chat.files.len(), 2);
        assert_eq!(s.chat.files[0]["name"], "old");
        assert!(s.chat.queued.is_none());
    }
    #[test]
    fn follow_only_new_successful_writes_and_respect_other_panels() {
        let mut s = State::default();
        s.chat.id = "c".into();
        s.chat.folder = json!({"id":"f"});
        s.page = Page::Chat;
        let patch = |id, content| json!({"type":"turns","chat":"c","from":0,"len":1,"turns":[{"role":"tool","tool_call_id":id,"edit":{"path":"a.rs"},"content":content}]});
        s.agent_event(&patch("1", "Error writing"));
        assert!(s.outbox.is_empty());
        s.panel = Panel::Changes;
        s.agent_event(&patch("2", "ok"));
        s.panel = Panel::Closed;
        s.agent_event(&patch("2", "ok"));
        assert!(s.outbox.is_empty());
        s.agent_event(&patch("3", "ok"));
        s.agent_event(&patch("3", "ok"));
        assert_eq!(s.outbox.len(), 1);
        assert_eq!(s.field("view-path"), "a.rs");
    }
    #[test]
    fn patches_replace_only_the_changed_tail() {
        let mut t = vec![json!(1), json!(2)];
        assert!(patch(&mut t, &json!({"from":1,"len":3,"turns":[3,4]})));
        assert_eq!(t, vec![json!(1), json!(3), json!(4)]);
        assert!(!patch(&mut t, &json!({"from":6,"len":7,"turns":[1]})));
    }
    #[test]
    fn held_tools_include_workers_and_never_answer_twice() {
        let mut s = State::default();
        s.chat.id = "c".into();
        s.chat.turns = vec![json!({"role":"tool","steps":[{"res":{"role":"tool","pending":{"id":"one"}}}]})];
        s.decide(false, "one".into(), false, None);
        s.decide(false, "one".into(), true, None);
        assert_eq!(s.outbox.len(), 1);
        assert_eq!(s.outbox[0]["args"][2]["approve"], false);
    }
    fn requests(s: &State) -> Vec<String> {
        let line = |r: &V| format!("{} {}", r["args"][0].as_str().unwrap_or_default(), text(&r["args"][1]));
        let reloads = ["GET /a/v1/chats", "GET /a/v1/folders"];
        s.outbox.iter().map(line).filter(|r| !reloads.contains(&r.as_str())).collect()
    }
    /// Answer the oldest request that asked for `route` with `value`.
    fn answer(s: &mut State, route: &str, value: V) {
        let at =
            s.outbox.iter().position(|r| r["args"][1] == route).unwrap_or_else(|| panic!("no request for {route}"));
        let id = s.outbox.remove(at)["id"].clone();
        s.receive(json!({"id":id,"reply":{"ok":true,"value":value}}));
    }
    fn ready(s: &mut State) {
        s.server = json!({"state":"running"});
        s.frame = json!({"models":[{"id":"ready","status":{"value":"loaded"}}]});
    }
    fn status(chat: &str, seq: u64, streaming: bool) -> V {
        json!({"type":"status","chat":chat,"seq":seq,"streaming":streaming})
    }
    fn say(chat: &str, seq: u64, content: &str) -> V {
        json!({"type":"turns","chat":chat,"seq":seq,"from":1,"len":2,"turns":[{"role":"assistant","content":content}]})
    }
    fn snapshot(id: &str, seq: u64, streaming: bool, content: &str) -> V {
        let turns = [json!({"role":"user","content":"q"}), json!({"role":"assistant","content":content})];
        json!({"id":id,"title":"T","folder":{"id":"f"},"turns":turns,"streaming":streaming,"seq":seq})
    }
    #[test]
    fn opening_another_chat_or_a_new_one_never_stops_a_reply() {
        let mut s = State::default();
        s.chat.id = "a".into();
        s.chat.streaming = true;
        s.open_chat("b".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        s.open_chat(String::new());
        assert!(!requests(&s).iter().any(|r| r.ends_with("/stop")), "{:?}", requests(&s));
    }
    #[test]
    fn a_chat_opened_from_another_page_brings_the_chat_page_once_it_is_read() {
        let mut s = State::default();
        s.page = Page::Chat;
        s.chat.id = "a".into();
        s.show_panel(Panel::Files);
        s.go(Page::Models);
        s.open_chat("b".into());
        assert_eq!((s.page, s.chat.id.as_str()), (Page::Models, "a"));
        s.outbox.retain(|r| r["args"][1] == "/a/v1/chats/b");
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        // the Files panel is back, and reads the folder of the chat that opened
        assert_eq!((s.page, s.panel, s.chat.id.as_str()), (Page::Chat, Panel::Files, "b"));
        assert!(requests(&s).iter().any(|r| r.contains("/tree?path=")), "{:?}", requests(&s));
        // another page opened while the chat is read stays
        s.go(Page::Models);
        s.open_chat("a".into());
        s.go(Page::Engine);
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 0, false, "x"));
        assert_eq!((s.page, s.chat.id.as_str()), (Page::Engine, "a"));
    }
    #[test]
    fn a_reply_that_ends_while_its_chat_is_being_reopened_leaves_the_composer_usable() {
        let mut s = State::default();
        s.chat.id = "a".into();
        s.chat.streaming = true;
        s.open_chat("b".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        s.open_chat("a".into());
        // The end of the reply reaches the app before the answer that was read while it still ran.
        s.agent_event(&status("a", 6, false));
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 5, true, "ab"));
        assert!(!s.chat.streaming);
        assert_eq!(s.chat.id, "a");
    }
    #[test]
    fn coming_back_continues_the_live_text_without_loss_or_repeats() {
        let mut s = State::default();
        s.chat.id = "b".into();
        s.open_chat("a".into());
        // before the snapshot (stale), after it, and the end
        s.agent_event(&say("a", 4, "a"));
        s.agent_event(&say("a", 6, "abc"));
        s.agent_event(&say("a", 7, "abcd"));
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 5, true, "ab"));
        assert_eq!(s.chat.turns.len(), 2);
        assert_eq!(s.chat.turns[1]["content"], "abcd");
        assert!(s.chat.streaming);
        // a duplicate or an old patch never takes text back
        s.agent_event(&say("a", 6, "abc"));
        assert_eq!(s.chat.turns[1]["content"], "abcd");
        s.agent_event(&say("a", 8, "abcde"));
        s.agent_event(&status("a", 9, false));
        assert_eq!(s.chat.turns[1]["content"], "abcde");
        assert!(!s.chat.streaming);
    }
    #[test]
    fn a_missed_event_reads_the_chat_again() {
        let mut s = State::default();
        s.chat.id = "a".into();
        s.chat.streaming = true;
        s.open_chat("b".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        s.open_chat("a".into());
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 5, true, "ab"));
        s.agent_event(&say("a", 6, "abc"));
        // 7 is lost
        s.agent_event(&say("a", 8, "abcde"));
        assert_eq!(requests(&s), ["GET /a/v1/chats/a"]);
        s.agent_event(&status("a", 9, false));
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 8, true, "abcde"));
        assert_eq!(s.chat.turns[1]["content"], "abcde");
        assert!(!s.chat.streaming, "the end that came while it was read is applied after");
    }
    #[test]
    fn a_new_connection_to_the_agent_reads_the_open_chat_again() {
        let mut s = State::default();
        s.chat.id = "a".into();
        s.chat.streaming = true;
        // the Agent stopped and came back: its replies are gone
        s.agent_event(&json!({"type":"resync"}));
        assert!(requests(&s).contains(&"GET /a/v1/chats/a".to_string()), "{:?}", requests(&s));
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 0, false, "ab"));
        assert!(!s.chat.streaming);
        assert_eq!(s.chat.turns[1]["content"], "ab");
    }
    #[test]
    fn switching_chats_keeps_the_screen_until_the_other_one_is_read() {
        let mut s = State::default();
        s.chat.id = "a".into();
        s.chat.turns = vec![json!({"role":"user","content":"q"})];
        s.open_chat("b".into());
        assert_eq!((s.chat.id.as_str(), s.chat.turns.len()), ("a", 1));
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        assert_eq!((s.chat.id.as_str(), s.chat.turns.len()), ("b", 2));
        // two clicks in a row: the one read last wins, an older answer is dropped
        s.open_chat("c".into());
        s.open_chat("a".into());
        answer(&mut s, "/a/v1/chats/c", snapshot("c", 0, false, "x"));
        assert_eq!(s.chat.id, "b");
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 0, false, "x"));
        assert_eq!(s.chat.id, "a");
        // a click on the chat that is open drops a pending switch
        s.open_chat("b".into());
        s.open_chat("a".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        assert_eq!(s.chat.id, "a");
    }
    #[test]
    fn a_queued_message_is_sent_when_its_chat_ends_in_the_background() {
        let mut s = State::default();
        ready(&mut s);
        s.chat.id = "a".into();
        s.chat.streaming = true;
        s.chat.queued = Some(json!({"text":"next","files":[],"agent":"work"}));
        s.open_chat("b".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        assert!(requests(&s).is_empty(), "{:?}", requests(&s));
        s.agent_event(&status("a", 3, false));
        let sent = requests(&s);
        assert!(sent.contains(&"POST /a/v1/chats/a/send".to_string()), "{sent:?}");
        let send = s.outbox.iter().find(|r| r["args"][1] == "/a/v1/chats/a/send").unwrap();
        assert_eq!(send["args"][2]["text"], "next");
        assert_eq!(s.chat.id, "b");
    }
    #[test]
    fn a_message_whose_chat_is_still_being_created_goes_out_after_leaving() {
        let mut s = State::default();
        ready(&mut s);
        s.chat.folder = json!({"id":"f"});
        s.fields.insert("message", "hello".into());
        s.send(false);
        assert_eq!(requests(&s), ["POST /a/v1/chats"]);
        s.open_chat(String::new());
        answer(&mut s, "/a/v1/chats", json!({"id":"n"}));
        assert!(requests(&s).contains(&"POST /a/v1/chats/n/send".to_string()), "{:?}", requests(&s));
    }
    #[test]
    fn running_chats_in_the_background_hold_back_a_restart() {
        let mut s = State::default();
        s.receive(json!({"event":"update","data":{"state":"ready","version":"1.1.0"}}));
        s.chat.id = "b".into();
        s.agent_event(&status("a", 1, true));
        s.restart_updated();
        assert!(s.outbox.is_empty());
        assert!(!s.error.is_empty());
        s.agent_event(&status("a", 2, false));
        s.error.clear();
        s.restart_updated();
        assert_eq!(s.outbox.iter().filter(|r| r["channel"] == "update:restart").count(), 1);
    }
    #[test]
    fn an_approval_in_a_chat_that_is_not_open_waits_there() {
        let mut s = State::default();
        s.chat.id = "b".into();
        let asked = json!({"role":"tool","content":"","pending":{"id":"p","kind":"edit"}});
        s.agent_event(&json!({"type":"turns","chat":"a","seq":4,"from":0,"len":1,"turns":[asked]}));
        assert!(s.chat.turns.is_empty() && s.chat.approval.id.is_empty());
        s.open_chat("a".into());
        let turns = [asked.clone()];
        answer(&mut s, "/a/v1/chats/a", json!({"id":"a","turns":turns,"streaming":true,"seq":4,"folder":{"id":"f"}}));
        assert_eq!(s.chat.approval.id, "p");
        s.decide(false, "p".into(), true, None);
        assert_eq!(requests(&s), ["POST /a/v1/chats/a/decide"]);
    }
    #[test]
    fn a_message_of_a_chat_that_was_stopped_in_the_background_comes_back_as_a_draft() {
        let mut s = State::default();
        ready(&mut s);
        s.chat.id = "a".into();
        s.chat.streaming = true;
        s.chat.queued = Some(json!({"text":"next","files":[]}));
        s.open_chat("b".into());
        answer(&mut s, "/a/v1/chats/b", snapshot("b", 0, false, "x"));
        s.agent_event(&json!({"type":"status","chat":"a","seq":3,"streaming":false,"stopped":true}));
        assert!(requests(&s).is_empty(), "{:?}", requests(&s));
        s.open_chat("a".into());
        answer(&mut s, "/a/v1/chats/a", snapshot("a", 3, false, "ab"));
        assert_eq!(s.field("message"), "next");
        assert!(s.chat.queued.is_none() && !s.chat.streaming);
    }
    #[test]
    fn the_list_never_takes_a_chat_back_to_an_older_state_and_deleting_forgets_it() {
        let mut s = State::default();
        s.agent_event(&status("a", 7, true));
        s.merge_listed(&json!([{"id":"a","streaming":false,"seq":5},{"id":"b","streaming":true,"seq":2}]));
        assert!(s.replies_running());
        s.agent_event(&status("a", 8, false));
        assert!(s.replies_running(), "b runs");
        s.cache.insert("selected-chat".into(), json!({"id":"b"}));
        s.modal = Some("delete-chat".into());
        s.confirm_chat_action();
        let deleting = s.outbox.iter().find(|r| r["args"][0] == "DELETE").unwrap()["id"].clone();
        s.receive(json!({"id":deleting,"reply":{"ok":true,"value":{}}}));
        assert!(!s.replies_running());
        // a new connection starts from what the Agent lists now
        s.agent_event(&status("a", 9, true));
        s.agent_event(&json!({"type":"resync"}));
        assert!(!s.replies_running());
    }
    #[test]
    fn a_new_connection_ends_a_conversation_with_salty_the_agent_no_longer_runs() {
        let mut s = State::default();
        s.salty.id = "e_1".into();
        s.salty.streaming = true;
        s.agent_event(&json!({"type":"resync"}));
        s.receive(json!({"id":s.outbox.iter().find(|r| r["args"][1] == "/a/v1/chats/e_1").unwrap()["id"],
            "reply":{"ok":false,"error":"no chat"}}));
        assert!(!s.salty.streaming);
    }
    #[test]
    fn queued_chat_waits_for_a_loaded_model() {
        let mut s = State::default();
        s.chat.folder = json!({"id":"folder"});
        s.server = json!({"state":"starting"});
        s.fields.insert("message", "hi".into());
        s.send(false);
        assert!(s.outbox.is_empty());
        s.server = json!({"state":"running"});
        s.frame = json!({"models":[{"id":"ready","status":{"value":"loaded"}}]});
        s.send_queued();
        s.send_queued();
        assert_eq!(s.outbox.len(), 1);
        s.receive(json!({"id":1,"reply":{"ok":true,"value":{"id":"abc"}}}));
        assert_eq!(s.outbox[1]["args"][1], "/a/v1/chats/abc/send");
        assert_eq!(s.outbox[1]["args"][3], true);
    }
}
