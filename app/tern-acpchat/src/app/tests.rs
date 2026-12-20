use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde_json::json;
use stencil_acp::{
	RpcError,
	catalog::{Launch as Via, Source},
	ext::{SteerOutcome, cursor},
};

use super::{
	agent::{client_caps, thinking, thinking_meta},
	answers::advertised_name,
	commands::{log_name, log_text, next_mode, next_value},
	events::{owner, turn_is_ours},
	input::{Escape, Shortcut, escape, plan_outcome, shortcut},
	prompts::{
		Gate, Lane, decoded_len, enqueue, limit_images, preempted_end, run_status, settled_of, taken,
	},
	render::{legacy_current, placeholder},
	requests::{Cancel, Scope, Sheet, withdrawn_error},
	session::{
		config_pick, legacy_find, list_request, mcp_for, merge_meta, place_of, saved_model,
		usable_dirs,
	},
	sign_in::{AuthNeed, auth_need, merge_methods},
	*,
};
use crate::{transcript::End, view::dock::Delivery};

/// `name` with modifiers (`"ctrl+r"`, `"shift+tab"`, a typed `"?"`).
fn chord(chord: &str) -> tern_sdk::Key {
	let mut key = tern_sdk::Key::default();
	let mut name = chord;
	while let Some((modifier, rest)) = name.split_once('+').filter(|(_, rest)| !rest.is_empty()) {
		match modifier {
			"ctrl" => key.ctrl = true,
			"alt" => key.alt = true,
			"shift" => key.shift = true,
			_ => break,
		}
		name = rest;
	}
	key.name = name.to_owned();
	if !(key.ctrl || key.alt) && name.chars().count() == 1 {
		key.text = Some(name.to_owned());
	}
	key
}

#[test]
fn claude_code_keys_reach_their_shortcuts() {
	for (keys, expected) in [
		("escape", Shortcut::Escape),
		("shift+tab", Shortcut::CycleThinking),
		("alt+m", Shortcut::CycleMode),
		("alt+up", Shortcut::Unqueue),
		("ctrl+enter", Shortcut::FollowUp),
		("ctrl+q", Shortcut::FollowUp),
		("ctrl+r", Shortcut::SearchHistory),
		("alt+p", Shortcut::PickModel),
		("alt+t", Shortcut::CycleThinking),
		("ctrl+o", Shortcut::ExpandAll),
		("ctrl+t", Shortcut::Todos),
	] {
		for empty in [true, false] {
			assert_eq!(shortcut(&chord(keys), empty), Some(expected), "{keys}");
		}
	}
	// On an empty draft only: elsewhere Ctrl+D deletes and `?` types.
	assert_eq!(shortcut(&chord("ctrl+d"), true), Some(Shortcut::Quit));
	assert_eq!(shortcut(&chord("ctrl+d"), false), None);
	assert_eq!(shortcut(&chord("?"), true), Some(Shortcut::Help));
	assert_eq!(shortcut(&chord("?"), false), None);
	// The composer's own keys pass.
	for keys in ["enter", "ctrl+j", "ctrl+_", "tab", "up", "a", "/", "@", "!", "#"] {
		assert_eq!(shortcut(&chord(keys), true), None, "{keys}");
	}
}

#[test]
fn esc_stops_a_turn_and_clears_a_draft_only_on_a_second_press() {
	assert_eq!(escape(true, true, true), Escape::Stop);
	assert_eq!(escape(true, false, false), Escape::Stop);
	assert_eq!(escape(false, true, false), Escape::Arm);
	assert_eq!(escape(false, true, true), Escape::Clear);
	assert_eq!(escape(false, false, false), Escape::Arm);
	assert_eq!(escape(false, false, true), Escape::Rewind);
}

#[test]
fn alt_m_cycles_claudes_modes_through_plan_and_wraps() {
	let modes: acp::SessionModeState = serde_json::from_value(json!({
		"currentModeId": "default",
		"availableModes": [
			{"id": "default", "name": "Default"},
			{"id": "acceptEdits", "name": "Accept Edits"},
			{"id": "plan", "name": "Plan Mode"},
			{"id": "bypassPermissions", "name": "Bypass Permissions"},
		],
	}))
	.expect("modes");
	let next = |current| next_mode(&modes, current).0.to_string();
	assert_eq!(next(Some("acceptEdits")), "plan");
	assert_eq!(next(Some("bypassPermissions")), "default");
	assert_eq!(next(None), "default");
}

#[test]
fn shift_tab_steps_the_thought_level_and_leaves_other_options() {
	let config: Vec<acp::SessionConfigOption> = serde_json::from_value(json!([
		{"id": "model", "name": "Model", "category": "model", "type": "select",
			"currentValue": "opus", "options": [{"value": "sonnet", "name": "Sonnet"}, {"value": "opus", "name": "Opus"}]},
		{"id": "effort", "name": "Thinking", "category": "thought_level", "type": "select",
			"currentValue": "high", "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
	]))
	.expect("config");
	let (id, value) =
		next_value(&config, &acp::SessionConfigOptionCategory::ThoughtLevel).expect("a level");
	assert_eq!((&*id.0, &*value.0), ("effort", "low"));
	assert_eq!(next_value(&config, &acp::SessionConfigOptionCategory::Mode), None);
}

#[test]
fn spawns_on_the_open_or_opening_session_are_root_others_nest() {
	let (open, child) = (acp::SessionId::new("sess-P"), acp::SessionId::new("a7f3c2"));
	assert_eq!(owner(&open, Some(&open), None), None);
	assert_eq!(owner(&child, Some(&open), None), Some("a7f3c2"));
	// A load replays the opening session's spawns before it is adopted.
	assert_eq!(owner(&open, None, Some(&open)), None);
	assert_eq!(owner(&child, Some(&child), Some(&open)), None);
	assert_eq!(owner(&child, None, Some(&open)), Some("a7f3c2"));
	// A session being created has no id yet: its spawns are root.
	assert_eq!(owner(&child, None, None), None);
}

#[test]
fn only_injected_and_started_turns_keep_a_steer_out_of_the_queue() {
	let outcome = |result: Value| SteerOutcome::parse(&result);
	assert!(taken(outcome(json!({"outcome": "injected"}))));
	assert!(taken(outcome(json!({"outcome": "startedNewTurn"}))));
	assert!(!taken(outcome(json!({"outcome": "promptRequired", "reason": "noRunningTurn"}))));
	assert!(!taken(outcome(json!({"outcome": "failed"}))));
	assert!(!taken(outcome(json!({}))));
	assert!(!taken(None));
}

/// A gate with a session, an idle agent that takes steers.
const IDLE: Gate =
	Gate { session: true, turn: false, stopping: false, steering: false, steers: true };

#[test]
fn an_unanswered_steer_holds_every_submission_and_the_queue() {
	let running = Gate { turn: true, ..IDLE };
	assert_eq!(running.lane(Delivery::Interrupt), Lane::Steer);
	// A second steer, or a prompt after the turn ended, would overtake
	// the first if it were refused.
	assert_eq!(Gate { steering: true, ..running }.lane(Delivery::Interrupt), Lane::Queue);
	assert_eq!(Gate { steering: true, ..IDLE }.lane(Delivery::Interrupt), Lane::Queue);
	assert!(!Gate { steering: true, ..IDLE }.drains());
	assert!(IDLE.drains());
	assert_eq!(IDLE.lane(Delivery::Interrupt), Lane::Prompt);
}

#[test]
fn enter_interrupts_a_running_turn_and_a_follow_up_waits_for_it() {
	let running = Gate { turn: true, ..IDLE };
	let plain = Gate { steers: false, ..running };
	// Without steering the turn stops so the prompt goes next.
	assert_eq!(plain.lane(Delivery::Interrupt), Lane::Interrupt);
	// A turn already stopping isn't stopped again.
	assert_eq!(Gate { stopping: true, ..plain }.lane(Delivery::Interrupt), Lane::Queue);
	assert_eq!(Gate { stopping: true, ..running }.lane(Delivery::Interrupt), Lane::Queue);
	// A follow-up neither steers nor stops the turn, and starts one when idle.
	assert_eq!(running.lane(Delivery::FollowUp), Lane::Queue);
	assert_eq!(plain.lane(Delivery::FollowUp), Lane::Queue);
	assert_eq!(IDLE.lane(Delivery::FollowUp), Lane::Prompt);
	assert!(!running.drains());
	assert_eq!(Gate { session: false, ..IDLE }.lane(Delivery::Interrupt), Lane::Queue);
	assert!(!Gate { session: false, ..IDLE }.drains());
}

/// A queued prompt `text` without images, sent with Enter.
fn queued(text: &str) -> Queued {
	Queued {
		text:        text.to_owned(),
		attachments: Vec::new(),
		delivery:    Delivery::Interrupt,
	}
}

/// A queued follow-up `text` without images, sent with Ctrl+Enter.
fn follow_up(text: &str) -> Queued {
	Queued { delivery: Delivery::FollowUp, ..queued(text) }
}

#[test]
fn prompts_that_interrupt_queue_ahead_of_follow_ups() {
	let mut queue = Vec::new();
	enqueue(&mut queue, follow_up("X"));
	enqueue(&mut queue, queued("A"));
	enqueue(&mut queue, follow_up("Y"));
	enqueue(&mut queue, queued("B"));
	assert_eq!(texts(&queue), ["A", "B", "X", "Y"]);
	// A refused steer goes back among them, never behind a follow-up.
	Steer { prompt: queued("S"), images: vec![], before: 4 }.requeue(&mut queue);
	assert_eq!(texts(&queue), ["A", "B", "S", "X", "Y"]);
}

/// The queue's texts, in order.
fn texts(queue: &[Queued]) -> Vec<&str> {
	queue.iter().map(|q| q.text.as_str()).collect()
}

#[test]
fn a_refused_steer_requeues_between_earlier_and_later_submissions() {
	// X was queued before steer A; B and C while A was out.
	let mut queue = vec![queued("X"), queued("B"), queued("C")];
	Steer { prompt: queued("A"), images: vec![], before: 1 }.requeue(&mut queue);
	assert_eq!(texts(&queue), ["X", "A", "B", "C"]);
	// Nothing queued before it: it goes first.
	let mut queue = vec![queued("B")];
	Steer { prompt: queued("A"), images: vec![], before: 0 }.requeue(&mut queue);
	assert_eq!(texts(&queue), ["A", "B"]);
	// Earlier prompts pulled back out: it never lands past the end.
	let mut queue = Vec::new();
	Steer { prompt: queued("A"), images: vec![], before: 2 }.requeue(&mut queue);
	assert_eq!(texts(&queue), ["A"]);
}

#[test]
fn a_withdrawn_or_cancelled_url_sheet_past_continue_gets_nothing_more() {
	let answered = Sheet::Link { elicitation: "e1".to_owned(), answered: true };
	assert!(!answered.owed());
	assert_eq!(answered.cancelled(), None);
	let open = Sheet::Link { elicitation: "e1".to_owned(), answered: false };
	assert!(open.owed());
	assert_eq!(open.cancelled(), Some(json!({"action": "cancel"})));
	assert_eq!(Sheet::Ask.cancelled(), Some(json!({"action": "cancel"})));
}

#[test]
fn cancelled_sheets_answer_in_their_requests_shape() {
	assert_eq!(Sheet::Permission.cancelled(), Some(json!({"outcome": {"outcome": "cancelled"}})));
	assert_eq!(Sheet::CursorAsk.cancelled(), Some(cursor::AskOutcome::Cancelled.to_result()));
	let plan = Sheet::Plan { tool_call: "t1".to_owned() };
	assert_eq!(plan.cancelled(), Some(cursor::PlanOutcome::Cancelled.to_result()));
	assert_eq!(withdrawn_error().code, -32800);
}

#[test]
fn esc_ends_its_sessions_requests_and_its_prompts_only() {
	let session =
		Scope::of(&acp::ElicitationSessionScope::new(acp::SessionId::new("sess-A")).into());
	assert_eq!(session, Scope::Session("sess-A".to_owned()));
	let request = Scope::of(&acp::ElicitationRequestScope::new(acp::RequestId::Number(7)).into());
	assert_eq!(request, Scope::Request(7));
	let named =
		Scope::of(&acp::ElicitationRequestScope::new(acp::RequestId::Str("x".into())).into());
	assert_eq!(named, Scope::Unscoped);

	let esc = Cancel { session: Some("sess-A"), requests: &[7] };
	assert!(session.ends(&esc));
	assert!(request.ends(&esc));
	assert!(Scope::Turn.ends(&esc));
	assert!(!Scope::Unscoped.ends(&esc));
	let other = Cancel { session: Some("sess-B"), requests: &[8] };
	assert!(!session.ends(&other));
	assert!(!request.ends(&other));
	// Withdrawing a request of ours ends only what it scopes, not the turn.
	let withdrawn = Cancel { session: None, requests: &[7] };
	assert!(request.ends(&withdrawn));
	assert!(!session.ends(&withdrawn));
	assert!(!Scope::Turn.ends(&withdrawn));
}

#[test]
fn mcp_servers_go_by_the_agents_transports() {
	let servers = vec![
		acp::McpServer::Stdio(acp::McpServerStdio::new("files", "/usr/bin/mcp-files")),
		acp::McpServer::Http(acp::McpServerHttp::new("docs", "https://mcp.example/docs")),
		acp::McpServer::Sse(acp::McpServerSse::new("events", "https://mcp.example/sse")),
	];
	// Goose and Kimi: HTTP only.
	let (kept, skipped) = mcp_for(&servers, &acp::McpCapabilities::new().http(true));
	assert_eq!(kept, servers[..2]);
	assert_eq!(skipped, ["events"]);
	// Vibe: none, stdio still goes.
	let (kept, skipped) = mcp_for(&servers, &acp::McpCapabilities::new());
	assert_eq!(kept, servers[..1]);
	assert_eq!(skipped, ["docs", "events"]);
	let both = acp::McpCapabilities::new().http(true).sse(true);
	let (kept, skipped) = mcp_for(&servers, &both);
	assert_eq!(kept, servers);
	assert!(skipped.is_empty());
}

#[test]
fn only_existing_absolute_directories_are_added() {
	let tmp = std::env::temp_dir();
	let missing = tmp.join("tern-acp-no-such-dir-4f1c");
	let relative = PathBuf::from("relative/dir");
	let dirs = vec![tmp.clone(), relative.clone(), missing.clone()];
	let (kept, skipped) = usable_dirs(&dirs);
	assert_eq!(kept, [tmp]);
	assert_eq!(skipped, [&relative, &missing]);
}

#[test]
fn auth_errors_and_gooses_missing_provider_open_the_sign_in_sheet() {
	let err = |code: i64, message: &str| RpcError { code, message: message.to_owned(), data: None };
	assert_eq!(
		auth_need(&err(-32000, "This client is no longer supported for Gemini Code Assist")),
		AuthNeed::SignIn
	);
	assert_eq!(
		auth_need(&err(
			-32603,
			"Failed to resolve provider: Configuration value not found: GOOSE_PROVIDER"
		)),
		AuthNeed::Configure
	);
	assert_eq!(auth_need(&err(-32603, "Internal error")), AuthNeed::None);
	assert_eq!(auth_need(&err(-32602, "Failed to resolve provider")), AuthNeed::None);
}

#[test]
fn images_past_the_agents_limits_stay_behind() {
	// `bytes` a multiple of 3: unpadded base64.
	let image = |bytes: usize| {
		acp::ContentBlock::Image(acp::ImageContent::new("AAAA".repeat(bytes / 3), "image/png"))
	};
	assert_eq!(decoded_len("AAAA"), 3);
	assert_eq!(decoded_len("AAA="), 2);
	assert_eq!(decoded_len("AA=="), 1);
	let blocks = vec![
		acp::ContentBlock::Text(acp::TextContent::new("look")),
		image(9),
		image(99),
		image(21),
		image(30),
	];
	let limits = ext::ImageLimits { max_bytes: Some(50), max_images: Some(2) };
	let mut prompt = crate::prompt::Prompt {
		blocks,
		images: vec![None, Some("large".into()), Some("kept".into()), Some("extra".into())],
		dropped: 0,
	};
	assert_eq!(limit_images(&mut prompt, &limits), 2);
	assert_eq!(prompt.images, [None, Some("kept".into())]);
	let blocks = prompt.blocks;
	let kept: Vec<u64> = blocks
		.iter()
		.filter_map(|b| match b {
			acp::ContentBlock::Image(i) => Some(decoded_len(&i.data)),
			_ => None,
		})
		.collect();
	assert_eq!(kept, [9, 21]);
	assert_eq!(blocks.len(), 3);
	let mut free =
		crate::prompt::Prompt { blocks: vec![image(9_999)], images: vec![None], dropped: 0 };
	assert_eq!(limit_images(&mut free, &ext::ImageLimits::default()), 0);
}

#[test]
fn a_plan_sheets_answer_reads_back_as_its_outcome() {
	for outcome in [
		cursor::PlanOutcome::Accepted,
		cursor::PlanOutcome::Rejected(Some("smaller steps".to_owned())),
		cursor::PlanOutcome::Rejected(None),
		cursor::PlanOutcome::Cancelled,
	] {
		assert_eq!(plan_outcome(&outcome.to_result()), outcome);
	}
	assert_eq!(plan_outcome(&json!({})), cursor::PlanOutcome::Cancelled);
}

#[test]
fn launch_options_pick_config_values_by_id_then_name() {
	// Antigravity's: models without their thinking levels, which a level
	// option of its own picks.
	let config: Vec<acp::SessionConfigOption> = serde_json::from_value(json!([
		{"id": "model", "name": "Model", "category": "model", "type": "select",
			"currentValue": "gemini-4-neon", "options": [
				{"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
				{"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"}]},
		{"id": "thought_level", "name": "Thinking Level", "category": "thought_level",
			"type": "select", "currentValue": "high", "options": [
				{"value": "high", "name": "High"}, {"value": "xhigh", "name": "Extra"}]},
	]))
	.expect("config");
	let pick = |category, wanted| {
		config_pick(&config, &category, wanted)
			.map(|(id, value, current)| (id.0.to_string(), value.0.to_string(), current))
	};
	let model = acp::SessionConfigOptionCategory::Model;
	let level = acp::SessionConfigOptionCategory::ThoughtLevel;
	let hit = |id: &str, value: &str, current| Some((id.to_owned(), value.to_owned(), current));
	assert_eq!(pick(model.clone(), "gemini 4 carbon"), hit("model", "gemini-4-carbon", false));
	assert_eq!(pick(model.clone(), "gemini-4-neon"), hit("model", "gemini-4-neon", true));
	// Its legacy list's id, which `--model` then sets.
	assert_eq!(pick(model, "gemini-4-neon-high"), None);
	assert_eq!(pick(level.clone(), "xhigh"), hit("thought_level", "xhigh", false));
	assert_eq!(pick(level.clone(), "extra"), hit("thought_level", "xhigh", false));
	assert_eq!(pick(level, "max"), None);
	assert_eq!(pick(acp::SessionConfigOptionCategory::Mode, "plan"), None);
}

#[test]
fn saved_antigravity_model_resolves_orchestrators_and_separate_effort() {
	let dir = tempfile::tempdir().expect("home");
	let folder = dir.path().join(".gemini/antigravity-cli");
	std::fs::create_dir_all(&folder).expect("settings folder");
	let path = folder.join("settings.json");
	std::fs::write(&path, r#"{"model":" Orchestrator (Neon) ","other":true}"#).expect("settings");
	let saved = crate::agy::default_model(dir.path()).expect("model");
	let config: Vec<acp::SessionConfigOption> = serde_json::from_value(json!([
		{"id":"model","name":"Model","category":"model","type":"select","currentValue":"neon",
		"options":[{"value":"neon","name":"Gemini Neon"},{"value":"orch","name":"Orchestrator (Neon)"}]},
		{"id":"level","name":"Effort","category":"thought_level","type":"select","currentValue":"low",
		"options":[{"value":"xhigh","name":"Extra"},{"value":"low","name":"Low"}]}
	]))
	.expect("options");
	let pick = |s: &str| saved_model(&config, None, s);
	assert!(
		matches!(pick(&saved), Some((crate::overlay::ModelChoice::Config(_, id), None)) if &*id.0 == "orch")
	);
	assert!(matches!(pick("Gemini Neon (XHigh)"), Some((_, Some(id))) if &*id.0 == "xhigh"));
	assert!(pick("Gemini Neon (Low)").is_none());
	assert!(pick("Retired").is_none());
	std::fs::write(path, "{").expect("incomplete settings");
	assert!(crate::agy::default_model(dir.path()).is_none());
}

#[test]
fn legacy_models_match_by_id_then_name_and_show_by_name() {
	let models = legacy::Models::from_response(&json!({
		"sessionId": "s",
		"models": {
			"currentModelId": "gemini-2.5-pro",
			"availableModels": [
				{"modelId": "gemini-2.5-pro", "name": "Gemini 2.5 Pro"},
				{"modelId": "gemini-2.5-flash", "name": "Gemini 2.5 Flash"}
			]
		}
	}))
	.expect("models state");
	assert_eq!(legacy_current(&models), "Gemini 2.5 Pro");
	assert_eq!(
		legacy_find(&models, "gemini-2.5-flash").map(|m| m.id.as_str()),
		Some("gemini-2.5-flash")
	);
	assert_eq!(
		legacy_find(&models, "gemini 2.5 flash").map(|m| m.id.as_str()),
		Some("gemini-2.5-flash")
	);
	assert!(legacy_find(&models, "gpt-5").is_none());
}

#[test]
fn a_custom_agent_without_a_name_takes_the_advertised_one() {
	let agent = |name: &str, source: Source| stencil_acp::catalog::Agent {
		id: "my-agent".to_owned(),
		name: name.to_owned(),
		cli: None,
		cli_path: None,
		launch: Via::Command {
			program: "my-agent".to_owned(),
			args:    Vec::new(),
			env:     Vec::new(),
		},
		source,
		version: None,
		icon: stencil_acp::catalog::AgentIcon::None,
		installed: None,
		available: true,
		typed: false,
	};
	let info = acp::Implementation::new("fast-agent", "0.3").title("Fast Agent".to_owned());
	assert_eq!(
		advertised_name(&agent("my-agent", Source::Custom), &info).as_deref(),
		Some("Fast Agent")
	);
	assert_eq!(advertised_name(&agent("", Source::Custom), &info).as_deref(), Some("Fast Agent"));
	let untitled = acp::Implementation::new("fast-agent", "0.3");
	assert_eq!(
		advertised_name(&agent("", Source::Custom), &untitled).as_deref(),
		Some("fast-agent")
	);
	assert_eq!(advertised_name(&agent("Mine", Source::Custom), &info), None);
	assert_eq!(advertised_name(&agent("my-agent", Source::BuiltIn), &info), None);
}

#[test]
fn a_refused_steer_keeps_its_own_images() {
	let image = crate::composer::Attachment::new(vec![1, 2], "image/png".to_owned());
	let prompt = Queued { attachments: vec![image.clone()], ..queued("look") };
	let mut queue = vec![queued("later")];
	Steer { prompt, images: vec![None], before: 0 }.requeue(&mut queue);
	assert_eq!(queue[0].attachments, [image]);
	assert!(queue[1].attachments.is_empty());
}

#[test]
fn own_tools_turn_off_fs_and_terminals() {
	let host = params(&client_caps(true));
	assert_eq!(host["fs"], json!({"readTextFile": true, "writeTextFile": true}));
	assert_eq!(host["terminal"], json!(true));
	assert_eq!(host["_meta"], json!({"terminal_output": true, "terminal-auth": true}));
	assert_eq!(host["plan"], json!({}));
	assert_eq!(host["subagents"], json!({}));
	let own = params(&client_caps(false));
	assert_eq!(own["fs"], json!({"readTextFile": false, "writeTextFile": false}));
	assert_eq!(own["terminal"], json!(false));
	assert_eq!(own["_meta"], json!({"terminal-auth": true}));
	assert_eq!(own["plan"], json!({}));
}

#[test]
fn claudes_thinking_follows_max_thinking_tokens() {
	let adaptive = json!({"type": "adaptive", "display": "summarized"});
	assert_eq!(thinking(None), Some(adaptive.clone()));
	assert_eq!(
		thinking(Some("8000")),
		Some(json!({"type": "enabled", "budgetTokens": 8000, "display": "summarized"}))
	);
	assert_eq!(thinking(Some("0")), None);
	assert_eq!(thinking(Some("lots")), Some(adaptive.clone()));
	let meta = thinking_meta(adaptive.clone());
	assert_eq!(
		Value::Object(meta.clone()),
		json!({"claudeCode": {"options": {"thinking": adaptive}}})
	);
	// A fork point rides along with it.
	let fork = ext::fork_meta("msg_1", Some("sha256:ab"), Some(2));
	let both = merge_meta(Some(meta), fork);
	assert!(both.contains_key("claudeCode"));
	assert_eq!(both["jetbrains"]["air"]["fork"]["messageId"], json!("msg_1"));
	assert_eq!(merge_meta(None, acp::Meta::new()), acp::Meta::new());
	// Flags typed with `claude` sit beside the thinking, not over it.
	let Value::Object(typed) = json!({"claudeCode": {"options": {"extraArgs": {"bare": null}}}})
	else {
		unreachable!("an object");
	};
	let both = merge_meta(Some(both), typed);
	assert_eq!(
		both["claudeCode"],
		json!({"options": {"thinking": adaptive, "extraArgs": {"bare": null}}})
	);
}

#[test]
fn refusal_auth_methods_merge_by_id_not_name() {
	let method = |id: &str, name: &str| {
		acp::AuthMethod::Agent(acp::AuthMethodAgent::new(id.to_owned(), name.to_owned()))
	};
	let mut methods = vec![method("oauth", "Sign in")];
	merge_methods(&mut methods, vec![
		method("oauth", "Sign in with a browser"),
		method("api-key", "Sign in"),
	]);
	let ids: Vec<&str> = methods.iter().map(|m| &*m.id().0).collect();
	assert_eq!(ids, ["oauth", "api-key"]);
	assert_eq!(methods[0], method("oauth", "Sign in"));
}

#[test]
fn qwen_turn_events_belong_to_their_session() {
	let open = acp::SessionId::new("s1");
	let ours = json!({"sessionId": "s1", "source": "goal"});
	let theirs = json!({"sessionId": "s2", "source": "goal"});
	let unnamed = json!({"source": "goal"});
	assert!(turn_is_ours(&ours, Some(&open)));
	assert!(!turn_is_ours(&theirs, Some(&open)));
	assert!(!turn_is_ours(&ours, None));
	assert!(turn_is_ours(&unnamed, Some(&open)));
}

#[test]
fn turns_settle_the_program_status() {
	let done = settled_of(&End::Response(json!({"stopReason": "end_turn"})));
	assert_eq!(done, (osc::State::Done, None));
	let stopped = settled_of(&End::Response(json!({"stopReason": "cancelled"})));
	assert_eq!(stopped, (osc::State::Idle, None));
	let failed = settled_of(&End::Failed { code: -32603, message: "quota".to_owned() });
	assert_eq!(failed, (osc::State::Error, Some("quota".to_owned())));
	assert_eq!(settled_of(&End::Interrupted), (osc::State::Idle, None));

	// Nothing happened yet: nothing to report.
	assert_eq!(run_status(None, false, None), None);
	assert_eq!(run_status(None, true, None), Some((osc::State::Working, None, None)));
	// A sheet blocks over a running turn; answered, the turn works on.
	let blocked = run_status(Some((osc::Kind::Permission, "npm test")), true, Some(&done));
	assert_eq!(blocked, Some((osc::State::Blocked, Some(osc::Kind::Permission), Some("npm test"))));
	assert_eq!(run_status(None, true, Some(&done)), Some((osc::State::Working, None, None)));
	assert_eq!(run_status(None, false, Some(&done)), Some((osc::State::Done, None, None)));
	assert_eq!(
		run_status(None, false, Some(&failed)),
		Some((osc::State::Error, None, Some("quota")))
	);
}

#[test]
fn sessions_from_elsewhere_open_in_their_own_folder() {
	let here = Path::new("/work/app");
	let launch = vec![PathBuf::from("/work/shared")];
	let theirs = vec![PathBuf::from("/work/lib-extra")];
	assert_eq!(place_of(here, &launch, Some(Path::new("/work/lib")), &theirs), Place {
		cwd:      PathBuf::from("/work/lib"),
		add_dirs: theirs.clone(),
	});
	assert_eq!(place_of(here, &launch, Some(here), &theirs), Place {
		cwd:      here.to_path_buf(),
		add_dirs: vec![PathBuf::from("/work/shared"), PathBuf::from("/work/lib-extra")],
	});
	assert_eq!(place_of(here, &launch, None, &launch), Place {
		cwd:      here.to_path_buf(),
		add_dirs: launch.clone(),
	});
}

#[test]
fn all_folders_lists_without_the_cwd_filter() {
	let here = Path::new("/work/app");
	let mine = params(&list_request(here, overlay::Scope::Here, None));
	assert_eq!(mine, json!({"cwd": "/work/app"}));
	let all = params(&list_request(here, overlay::Scope::All, Some("c2".to_owned())));
	assert_eq!(all, json!({"cursor": "c2"}));
}

#[test]
fn an_exported_log_has_each_message_then_stderr_and_initialize() {
	let at = Timestamp::from_second(1_791_892_800).expect("a timestamp");
	assert_eq!(log_name("claude", at), "claude-20261013-120000.jsonl");
	let message = |direction, json: &str| traffic::Message {
		at,
		direction,
		method: Some("session/new".to_owned()),
		id: Some(json!(1)),
		error: false,
		bytes: json.len(),
		json: json.to_owned(),
	};
	let messages = vec![
		message(traffic::Direction::Out, r#"{"jsonrpc":"2.0","id":1,"method":"session/new"}"#),
		message(traffic::Direction::In, r#"{"jsonrpc":"2.0","id":1,"res … [truncated: 99 bytes]"#),
	];
	let init: acp::InitializeResponse = serde_json::from_value(json!({
		"protocolVersion": 1,
		"agentInfo": {"name": "claude-agent-acp", "version": "1.2.3"},
		"authMethods": [{"id": "claude-login", "name": "Log in"}]
	}))
	.expect("an initialize answer");
	let text = log_text(&messages, &["boom".to_owned()], Some(&init));
	let lines: Vec<Value> = text
		.lines()
		.map(|l| serde_json::from_str(l).expect("a JSON line"))
		.collect();
	assert_eq!(lines.len(), 3);
	assert_eq!(lines[0]["dir"], json!("out"));
	assert_eq!(lines[0]["json"]["method"], json!("session/new"));
	assert_eq!(lines[1]["dir"], json!("in"));
	assert!(lines[1]["json"].is_string(), "a cut message stays text");
	assert_eq!(lines[2]["stderr"], json!(["boom"]));
	assert_eq!(lines[2]["initialize"]["agentInfo"]["version"], json!("1.2.3"));
	assert_eq!(lines[2]["initialize"]["authMethods"], json!(["claude-login"]));
	let empty: Value = serde_json::from_str(&log_text(&[], &[], None)).expect("one JSON line");
	assert_eq!(empty, json!({"stderr": [], "initialize": null}));
}

#[test]
fn preempted_turns_quiet_cancellations_without_hiding_failures() {
	let cancelled = json!({"stopReason": "cancelled", "usage": {"totalTokens": 42}});
	assert!(matches!(
		preempted_end(End::Response(cancelled.clone())),
		End::Preempted(Some(v)) if v == cancelled
	));
	assert!(matches!(preempted_end(End::Interrupted), End::Preempted(None)));
	assert!(matches!(
		preempted_end(End::Response(json!({"stopReason": "end_turn"}))),
		End::Response(_)
	));
	assert!(matches!(
		preempted_end(End::Failed { code: -32603, message: "boom".to_owned() }),
		End::Failed { .. }
	));
	assert_eq!(settled_of(&End::Preempted(None)), (osc::State::Idle, None));
}

#[test]
fn composer_placeholder_uses_session_title_once_named() {
	assert_eq!(
		serde_json::to_value(placeholder(Some("Frame queue"), "Antigravity")).unwrap(),
		json!([{"t": "“Frame queue”", "s": "em"}])
	);
	assert_eq!(
		serde_json::to_value(placeholder(Some("   "), "Antigravity")).unwrap(),
		json!("Ask Antigravity — / commands · @ files")
	);
	assert_eq!(
		serde_json::to_value(placeholder(None, "Antigravity")).unwrap(),
		json!("Ask Antigravity — / commands · @ files")
	);
}
