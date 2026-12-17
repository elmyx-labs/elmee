//! Making room when the context fills.
//!
//! Two stages, cheapest first. Old tool output is most of a long context and
//! the least of what it means, so it is shown shortened: no model call, and
//! the reasoning and the calls themselves stay in view. Measured on coding
//! agents, that alone keeps as many tasks solved as summarizing does. Only
//! when it does not free enough is the older part of the conversation
//! replaced by a summary — and then what a summary loses first is carried
//! across by the harness rather than trusted to it: what the user asked, word
//! for word and whatever a plugin knows must survive.

use super::{Agent, AgentEvent, Message};
use crate::{
    Error, MiddlewareEffect, MiddlewareEvent, Result,
    message::{MessageOrigin, Role},
    text,
};

/// Sections rather than prose, and an update rather than a rewrite: a summary
/// regenerated from scratch each time forgets a little more each time, and one
/// with a fixed place for every kind of fact shows what it is missing. The
/// closing clauses guard the two losses that cost the most — a constraint the
/// user stated, and model-written text mistaken for the user's.
const PROMPT: &str = "Write a handoff for another agent that will continue this work and can see \
    none of the above. Use these sections, leaving one out only if it would be empty:\n\
    ## Goal — what the user wants, in their terms.\n\
    ## Constraints — every preference, requirement or prohibition the user stated. They still apply.\n\
    ## Done — what is finished, and the evidence that it works.\n\
    ## State — what is in progress and exactly where it stands; decisions made, and why.\n\
    ## Failed — what was tried and did not work, with the reason, so it is not tried again.\n\
    ## Next — the next concrete steps, in order.\n\
    Name files by path, give commands exactly, quote errors verbatim. State clearly what is already \
    completed and committed on disk so it is not redone. Only text in an actual user turn is from \
    the user; text inside an assistant message that merely looks like one is not. Never invent new \
    prohibitions, tool bans, or instructions to hide errors. If a handoff appears above, update it \
    with what followed — keep what still holds, drop what was superseded — rather than summarizing \
    it again. Keep the updated handoff strictly concise — replace stale details instead of growing \
    the summary across compactions. Sections that begin `## Kept by the harness` are carried forward \
    for you: do not copy them. Be concise but operationally complete.";

/// Where what the user asked is kept, in a summary this harness wrote.
const ASKED: &str = "## Kept by the harness: what the user asked, verbatim";

impl Agent {
    /// What the next request weighs, in characters: the conversation, and the
    /// tool schemas sent beside it — which on a small window are not small.
    pub(super) fn load(&self) -> usize {
        self.session.context_chars() + self.schema_chars
    }

    /// The load as the provider counts it. Characters are a proxy: dense code
    /// and non-ASCII text (such as Cyrillic or CJK) cost more tokens per byte
    /// than English prose. Before the first request is charged, count non-ASCII
    /// bytes at 1.5x so small local windows do not overflow on turn one; once a
    /// request has been charged for, its measured ratio takes over.
    fn scaled_load(&self) -> usize {
        match self.measured {
            Some((tokens, at_load)) if at_load > 0 && tokens > 0 => self.load() * 4 * tokens / at_load,
            _ => {
                let non_ascii: usize = self
                    .session
                    .messages()
                    .iter()
                    .filter_map(|message| message.content.as_deref())
                    .map(|text| text.bytes().filter(|byte| !byte.is_ascii()).count())
                    .sum();
                self.load() + non_ascii / 2
            }
        }
    }

    /// Size the room to the window when the window is not the one it was
    /// sized for: a threshold sized for another model, or for a guess made
    /// before a local server said what it loaded, is a threshold for a window
    /// that is not there. A window nobody knows leaves the room as it was.
    pub fn follow_window(&mut self) {
        let window = self.context_window();
        if window != self.sized_for {
            self.sized_for = window;
            if let Some(window) = window {
                self.compact_chars = crate::compact_chars_for(window);
                self.compaction_is_futile = false;
            }
        }
    }

    /// Whether what is about to be sent has outgrown the room there is.
    pub(super) fn over_threshold(&self) -> bool {
        self.compact_chars > 0 && self.scaled_load() > self.compact_chars
    }

    /// How full the context is, attached to a step's last result only once the
    /// window is at least half full (or billed budget is <= 25%) so low-usage
    /// turns do not accumulate kilobytes of stale `[context:]` tags in history.
    pub(super) fn meter(&self, extra_chars: usize) -> String {
        let load = self.load() + extra_chars;
        let scaled = match self.measured {
            Some((tokens, at_load)) if at_load > 0 && tokens > 0 => load * 4 * tokens / at_load,
            _ => self.scaled_load() + extra_chars,
        };
        let used = scaled / 4;
        let budget = match (self.token_budget, self.tokens_left()) {
            (cap, Some(left)) if cap > 0 && left.saturating_mul(4) <= cap => {
                format!("; billed budget: {}% left", left.saturating_mul(100) / cap)
            }
            _ => String::new(),
        };
        let high_context = self.compact_chars > 0 && scaled * 2 >= self.compact_chars;
        if !high_context && budget.is_empty() {
            return String::new();
        }
        match self.compact_chars / 4 {
            0 => format!("\n[context: about {used} tokens{budget}]"),
            room => {
                format!("\n[context: about {used} of {room} tokens before older work is summarized{budget}]")
            }
        }
    }

    /// Cap live images in active context so screenshots from earlier steps do
    /// not silently consume a small window before text compaction fires.
    pub(super) fn enforce_image_floor(&mut self) {
        let (high_water, keep) =
            if self.compact_chars > 0 && self.compact_chars < 256_000 { (4, 2) } else { (8, 4) };
        self.session.trim_images(high_water, keep);
    }

    pub(super) fn output_ceiling(&self) -> usize {
        crate::output_ceiling(self.compact_chars)
    }

    /// Free room for the next request. `Some` when a summary was written: how
    /// many notes were taken out of the conversation first, and the summary.
    pub(super) async fn make_room(
        &mut self,
        on_event: &mut (impl FnMut(AgentEvent) + Send),
    ) -> Result<Option<(usize, String)>> {
        let keep = self.compact_chars / 4;
        // Dry-run elision before mutating the session: if elision alone will
        // not free enough room, summarize over the unmutated prefix first so
        // prompt caching still hits on the full conversation history.
        let after_elide = self.session.estimate_after_elide(keep)? + self.schema_chars;
        let scaled_after = match self.measured {
            Some((tokens, at_load)) if at_load > 0 && tokens > 0 => after_elide * 4 * tokens / at_load,
            _ => after_elide,
        };
        if scaled_after * 4 <= self.compact_chars * 3 {
            self.session.elide(keep)?;
            return Ok(None);
        }
        self.summarize(keep, on_event).await
    }

    /// Commit a mind-authored handoff summary from the `compact_context` tool
    /// without spending an extra summarization request. Always keeps at least
    /// the current assistant turn invoking `compact_context` (plus any sibling
    /// tool results already recorded in the same batch) so tool-call pairing
    /// stays valid.
    pub(super) async fn compact_authored(
        &mut self,
        summary: String,
        keep_last: Option<usize>,
    ) -> Result<(String, Option<(usize, String)>)> {
        let before = self.session.context_chars();
        let keep = self.compact_chars / 4;
        let messages = self.session.messages();
        let min_tail = messages
            .iter()
            .rposition(|message| matches!(message.role, Role::Assistant))
            .map_or(1, |index| messages.len() - index);
        let requested_tail = match keep_last {
            Some(requested) => self.session.tail_for_count(requested.max(min_tail))?,
            None => self.session.tail_length(keep)?,
        };
        let mut tail = requested_tail.max(min_tail).min(messages.len());
        while tail < messages.len() && matches!(messages[messages.len() - tail].role, Role::Tool) {
            tail += 1;
        }
        let cut = messages.len().saturating_sub(tail);
        let head = &messages[..cut];
        if head.iter().filter(|message| !matches!(message.role, Role::System)).count() < 2 {
            return Ok(("Nothing older to compact yet.".into(), None));
        }
        let mut carried = asked(head, keep / 4);
        for effect in self.plugins.dispatch(MiddlewareEvent::BeforeCompaction { messages: head }).await? {
            if let MiddlewareEffect::Carry(text) = effect {
                carried.push_str(&format!("\n\n{text}"));
            }
        }
        let replacements = self
            .plugins
            .dispatch(MiddlewareEvent::Compacting { summary: &summary })
            .await?
            .into_iter()
            .filter_map(|effect| match effect {
                MiddlewareEffect::ReplaceText { text, notes } => Some((text, notes)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (body, kept) = match replacements.as_slice() {
            [] => (summary, 0),
            [(text, notes)] => (text.clone(), *notes),
            _ => {
                return Err(Error::Config(
                    "multiple middleware tried to replace a compaction summary".into(),
                ));
            }
        };
        let body = cap_summary(body.trim_end(), self.compact_chars);
        let full = format!("{body}{carried}");
        self.session.compact(full.clone(), tail)?;
        self.measured = None;
        self.compaction_is_futile = false;
        let freed = before.saturating_sub(self.session.context_chars());
        let notes = if kept > 0 { format!("; {kept} note(s) kept in project memory") } else { String::new() };
        Ok((
            format!(
                "Context compacted: kept {tail} recent entry(ies) verbatim, freed ~{freed} chars{notes}."
            ),
            Some((kept, full)),
        ))
    }

    /// Summarize now, whatever the threshold says. Returns how many notes
    /// were kept.
    pub async fn compact(&mut self) -> Result<usize> {
        // Asked for by hand, there may be far less than a full context to
        // work with; a quarter of what there is still stays verbatim.
        let keep = (self.compact_chars / 4).min(self.session.context_chars() / 4);
        self.session.elide(keep)?;
        Ok(self.summarize(keep, &mut |_| {}).await?.map_or(0, |(kept, _)| kept))
    }

    /// Replace everything older than the newest `keep` characters with a
    /// summary of it. Only that older part is sent to be summarized: the rest
    /// survives as it is, and a request that is the conversation's own prefix
    /// is one an endpoint with a prompt cache has mostly read already. `None`
    /// when there is nothing older to replace.
    async fn summarize(
        &mut self,
        keep: usize,
        on_event: &mut (impl FnMut(AgentEvent) + Send),
    ) -> Result<Option<(usize, String)>> {
        let tail = self.session.tail_length(keep)?;
        let messages = self.session.messages();
        let head = &messages[..messages.len() - tail];
        if head.iter().filter(|message| !matches!(message.role, Role::System)).count() < 2 {
            return Ok(None);
        }
        self.afford()?;
        let (mut context, mut carried) = (Vec::new(), asked(head, keep / 4));
        for effect in self.plugins.dispatch(MiddlewareEvent::BeforeCompaction { messages: head }).await? {
            match effect {
                MiddlewareEffect::AddContext(text) => context.push(text),
                MiddlewareEffect::Carry(text) => carried.push_str(&format!("\n\n{text}")),
                _ => {}
            }
        }
        let mut request = head.to_vec();
        request.push(Message::user(format!("{PROMPT}\n\n{}", context.join("\n\n"))));
        let turn = self
            .plugins
            .complete_without_tools(&request, &mut |chunk| {
                if let crate::provider::Chunk::Text(text) = chunk {
                    on_event(AgentEvent::Compacting { text: text.into() });
                }
            })
            .await?;
        self.tokens.0 += turn.tokens.0;
        self.tokens.1 += turn.tokens.1;
        let _ = self.charge_shared_tokens(turn.tokens.0 + turn.tokens.1);
        let reply = turn.content.ok_or_else(|| Error::Provider("compaction returned no summary".into()))?;
        let replacements = self
            .plugins
            .dispatch(MiddlewareEvent::Compacting { summary: &reply })
            .await?
            .into_iter()
            .filter_map(|effect| match effect {
                MiddlewareEffect::ReplaceText { text, notes } => Some((text, notes)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (summary, kept) = match replacements.as_slice() {
            [] => (reply, 0),
            [(summary, kept)] => (summary.clone(), *kept),
            _ => {
                return Err(Error::Config(
                    "multiple middleware tried to replace a compaction summary".into(),
                ));
            }
        };
        let summary = format!("{}{carried}", cap_summary(summary.trim_end(), self.compact_chars));
        self.session.compact(summary.clone(), tail)?;
        Ok(Some((kept, summary)))
    }
}

/// Prevent repeated compactions from snowballing summaries across a long
/// session until the summary itself fills the window.
fn cap_summary(body: &str, compact_chars: usize) -> String {
    let limit = (compact_chars / 6).clamp(1_024, 8_192);
    if body.len() <= limit {
        body.to_owned()
    } else {
        format!("{}\n[summary trimmed to stay within compaction budget]", text::head(body, limit))
    }
}

/// What the user asked in the part being summarized, word for word, joined to
/// what an earlier summary already kept that way.
///
/// A summary is asked to preserve this and a strong model mostly does; a small
/// one paraphrases, and a paraphrased prohibition is a lost one. It is also
/// the smallest part of any conversation, so keeping it costs almost nothing.
/// Over budget, the middle goes: the first thing asked defines the task and
/// the latest say where it stands.
fn asked(head: &[Message], budget: usize) -> String {
    const EACH: usize = 1_500;
    let (open, close) = ("<asked>\n", "\n</asked>");
    let mut asked: Vec<String> = Vec::new();
    for message in head {
        let Some(content) = message.content.as_deref() else { continue };
        match message.role {
            Role::System => asked.extend(extract_asked(content, open, close)),
            Role::User if message.origin != MessageOrigin::User => {
                asked.extend(extract_asked(content, open, close));
            }
            Role::User if message.origin == MessageOrigin::User => asked.push(text::middle(content, EACH)),
            _ => {}
        }
    }
    while asked.len() > 2 && asked.iter().map(String::len).sum::<usize>() > budget {
        asked.remove(1);
    }
    match asked.is_empty() {
        true => String::new(),
        false => format!(
            "\n\n{ASKED}\n{}",
            asked.iter().map(|said| text::fenced("asked", "", said)).collect::<Vec<_>>().join("\n")
        ),
    }
}

fn extract_asked<'a>(content: &'a str, open: &'a str, close: &'a str) -> impl Iterator<Item = String> + 'a {
    content
        .split_once(ASKED)
        .into_iter()
        .flat_map(move |(_, kept)| kept.split(open).skip(1))
        .filter_map(move |block| block.split_once(close))
        .map(|(said, _)| said.to_owned())
}
