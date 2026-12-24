//! Reflow: turning it on, its shortcut, and the agent that writes for it. What
//! is orange for dictation is blue here, as in the overlay.

use egui::Ui;
use flow_core::config::{ConfigPatch, HotkeyAction, HotkeysConfig, OverlayStyle, ReflowAgent, ReflowConfig};
use flow_core::hotkeys::display_tokens;
use flow_core::path;
use flow_core::protocol::settings::{ReflowStatus, Request};

use super::hotkeys::{hook_notice, problem_for};
use super::{Cx, Page, PageId};
use crate::backend::Pending;
use crate::components::{
    Button, Group, HotkeyRecorder, Notice, Select, SelectOption, SettingRow, TextField, Toggle, Tone, page_header,
};
use crate::design::text::{self, TextStyle};
use crate::design::tokens;
use crate::util::format::error_message;

#[derive(Default)]
pub struct Reflow {
    /// The settings that were checked last, and what came of it.
    checked: Option<ReflowConfig>,
    checking: Option<Pending<ReflowStatus>>,
    status: ReflowStatus,
}

fn agents() -> Vec<SelectOption<ReflowAgent>> {
    ReflowAgent::ALL.into_iter().map(|agent| SelectOption::new(agent, agent.name())).collect()
}

/// The agent's models after its default, and the configured one if it is not among them.
fn model_options(status: &ReflowStatus, current: &str) -> Vec<SelectOption<String>> {
    let mut options = vec![SelectOption::new(String::new(), "Default")];
    options.extend(status.models.iter().map(|model| SelectOption::new(model.id.clone(), model.name.clone())));
    if options.iter().all(|option| option.value != current) {
        options.push(SelectOption::new(current.to_string(), current));
    }
    options
}

fn validate_url(url: &str) -> Option<String> {
    let url = url.trim();
    let web = url.starts_with("http://") || url.starts_with("https://");
    (!web).then(|| "Write the whole address, such as http://localhost:11434/v1.".into())
}

fn agent_description(agent: ReflowAgent) -> &'static str {
    match agent {
        ReflowAgent::Codex => "OpenAI's Codex, on your ChatGPT plan.",
        ReflowAgent::Claude => "Anthropic's Claude Code, on your Claude plan.",
        ReflowAgent::Antigravity => "Google's Antigravity (agy), on your Google account.",
        ReflowAgent::Opencode => "OpenCode, with any provider you connected to it.",
        ReflowAgent::Local => "A model on your own machine: Ollama, LM Studio or any OpenAI-compatible server.",
    }
}

impl Reflow {
    /// Asks the main process about the agent, again whenever its settings change.
    fn check(&mut self, cx: &Cx<'_>, reflow: &ReflowConfig) {
        // Which model is picked says nothing about the agent.
        let wanted = ReflowConfig {
            model: String::new(),
            voice: false,
            web_search: false,
            read_before_cursor: false,
            ..reflow.clone()
        };
        if reflow.enabled && self.checked.as_ref() != Some(&wanted) {
            self.status = ReflowStatus::default();
            self.checking = Some(cx.link.call(Request::ReflowCheck(wanted.clone())));
            self.checked = Some(wanted);
        }
        if let Some(result) = self.checking.as_mut().and_then(Pending::take) {
            self.checking = None;
            self.status = result
                .unwrap_or_else(|err| ReflowStatus { problem: Some(error_message(&err)), ..ReflowStatus::default() });
        }
    }

    /// Whether the agent can be used, under its select.
    fn status_notice(&mut self, ui: &mut Ui) {
        let again = |ui: &mut Ui| Button::new("Check again").small().show(ui).clicked();
        let clicked = if self.checking.is_some() {
            Notice::new(Tone::Info, "Looking for it…").show(ui);
            false
        } else if let Some(problem) = &self.status.problem {
            Notice::new(Tone::Warn, problem).show_with_action(ui, again)
        } else if let Some(found) = &self.status.found {
            Notice::new(Tone::Ok, "Ready.").mono_suffix(found).show(ui);
            false
        } else {
            false
        };
        if clicked {
            self.checked = None;
        }
    }

    fn agent_group(&mut self, ui: &mut Ui, cx: &mut Cx<'_>, reflow: &ReflowConfig) {
        let local = reflow.agent == ReflowAgent::Local;
        SettingRow::new("Agent", agent_description(reflow.agent)).show_with(
            ui,
            |ui| {
                let select = Select::new("reflow.agent", Some(&reflow.agent), &agents()).width(240.0).show(ui);
                if let Some(agent) = select.changed.filter(|agent| *agent != reflow.agent) {
                    // They belong to the other agent.
                    cx.config.patch(vec![
                        ConfigPatch::set(path!["reflow", "agent"], agent.as_str()),
                        ConfigPatch::remove(path!["reflow", "model"]),
                        ConfigPatch::remove(path!["reflow", "command"]),
                    ]);
                }
            },
            |ui| {
                if reflow.enabled {
                    ui.add_space(12.0);
                    self.status_notice(ui);
                }
            },
        );

        let default = match reflow.agent {
            ReflowAgent::Claude => "Default is Haiku, the quickest.",
            ReflowAgent::Local => "Default is the first one the server lists.",
            _ => "Default is whatever the agent uses. A small, quick one suits this best.",
        };
        SettingRow::new("Model", default).show(ui, |ui| {
            let options = model_options(&self.status, &reflow.model);
            if let Some(v) = Select::new("reflow.model", Some(&reflow.model), &options).width(240.0).show(ui).changed {
                cx.config.set(path!["reflow", "model"], v);
            }
        });

        let can_search = reflow.agent.can_search();
        let search = if can_search {
            "Lets the agent look up facts when it needs to, which takes a few seconds longer. Its searches, which can \
             include words from your text, go to its search service."
        } else if local {
            "Not available with a local model."
        } else {
            "Not available with Antigravity: it cannot be allowed to search and nothing else."
        };
        SettingRow::new("Web search", search).disabled(!can_search).show(ui, |ui| {
            let toggle = Toggle::new(reflow.web_search && can_search).disabled(!can_search);
            if let Some(v) = toggle.color(tokens(ui.ctx()).cloud).show(ui).changed {
                cx.config.set(path!["reflow", "web_search"], v);
            }
        });

        if local {
            SettingRow::new("Server address", "Where the server answers, up to and including /v1.").show(ui, |ui| {
                let field = TextField::new("reflow.local_url", &reflow.local_url).width(280.0).mono();
                if let Some(v) = field.validate(&validate_url).show(ui).committed {
                    cx.config.set(path!["reflow", "local_url"], v.trim());
                }
            });
        } else {
            SettingRow::new("Program", "Its full path, if Flow does not find it by itself.").show(ui, |ui| {
                let field = TextField::new("reflow.command", &reflow.command).width(280.0).mono();
                if let Some(v) = field.placeholder("Found automatically").show(ui).committed {
                    cx.config.set(path!["reflow", "command"], v.trim());
                }
            });
        }
    }
}

impl Page for Reflow {
    fn ui(&mut self, ui: &mut Ui, cx: &mut Cx<'_>) {
        let t = tokens(ui.ctx());
        let config = cx.config.config();
        let (reflow, hotkeys) = (config.reflow.clone(), config.hotkeys.clone());
        let hidden = config.overlay.style == OverlayStyle::None;
        self.check(cx, &reflow);

        let keys = display_tokens(&hotkeys.reflow).join("+");
        let lead = if reflow.voice {
            format!(
                "Hold {keys}, say what you want and let go: your coding agent writes it at the cursor, or changes what \
                 you have highlighted."
            )
        } else {
            format!(
                "Press {keys} and your coding agent finishes what you are writing, or rewords what you have \
                 highlighted. Press it again to put the text in."
            )
        };
        page_header(ui, "Reflow", Some(&lead));
        hook_notice(ui, cx);

        let mut open_general = false;
        Group::new("Reflow").show(ui, |ui| {
            SettingRow::new(
                "Use Reflow",
                "Off by default. When on, pressing the shortcut sends the highlighted text, or the text before the \
                 cursor, to the agent below.",
            )
            .show_with(
                ui,
                |ui| {
                    if let Some(v) = Toggle::new(reflow.enabled).color(t.cloud).show(ui).changed {
                        cx.config.set(path!["reflow", "enabled"], v);
                    }
                },
                |ui| {
                    if reflow.enabled && hidden {
                        ui.add_space(12.0);
                        let text = "The overlay is hidden, so you will not see the text before you accept it.";
                        let open = |ui: &mut Ui| Button::new("Open General").small().show(ui).clicked();
                        open_general = Notice::new(Tone::Warn, text).show_with_action(ui, open);
                    }
                },
            );

            let row = SettingRow::new(
                "Shortcut",
                if reflow.voice {
                    "Hold it while you speak, or tap it and speak. Esc, or typing on, cancels."
                } else {
                    "Press to ask, and again to accept. Esc, or typing on, dismisses the text."
                },
            );
            let default = HotkeysConfig::default().reflow;
            let control = |ui: &mut Ui| {
                let recorder = HotkeyRecorder::new("hotkeys.reflow", &hotkeys.reflow, "Reflow").default_value(&default);
                if let Some(binding) = recorder.show(ui, cx.link, cx.events) {
                    cx.config.set(path!["hotkeys", "reflow"], binding);
                }
            };
            match problem_for(&hotkeys, true, HotkeyAction::Reflow) {
                Some(problem) => row.show_with(ui, control, |ui| {
                    ui.add_space(8.0);
                    text::paragraph(ui, problem, TextStyle::CAPTION, t.danger);
                }),
                None => row.show(ui, control),
            }

            SettingRow::new(
                "Say what you want",
                "Say what to write, or how to change the text, and it is typed for you. After a tap, Flow stops \
                 listening when you pause. Say nothing and the agent suggests how to go on; press again to accept.",
            )
            .show(ui, |ui| {
                if let Some(v) = Toggle::new(reflow.voice).color(t.cloud).show(ui).changed {
                    cx.config.set(path!["reflow", "voice"], v);
                }
            });

            SettingRow::new(
                "Read the text before the cursor",
                "With nothing highlighted, Flow selects and copies it for a moment. When off, Reflow only sees \
                 highlighted text.",
            )
            .show(ui, |ui| {
                if let Some(v) = Toggle::new(reflow.read_before_cursor).color(t.cloud).show(ui).changed {
                    cx.config.set(path!["reflow", "read_before_cursor"], v);
                }
            });
        });

        Group::new("Agent")
            .description(
                "Flow runs the agent's own program, on the account you signed in to it with. Apart from web \
                 search, if you allow it, its tools are off.",
            )
            .show(ui, |ui| self.agent_group(ui, cx, &reflow));

        if open_general {
            cx.go_to(PageId::General);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::PageHarness;

    fn page(reflow: serde_json::Value) -> PageHarness {
        let mut p = PageHarness::new(PageId::Reflow, json!({ "general": { "onboarded": true }, "reflow": reflow }));
        settle(&mut p);
        p
    }

    fn settle(p: &mut PageHarness) {
        for _ in 0..6 {
            p.frame();
        }
    }

    fn checks(p: &PageHarness) -> Vec<ReflowAgent> {
        let agent = |request: &Request| match request {
            Request::ReflowCheck(config) => Some(config.agent),
            _ => None,
        };
        p.requests().iter().filter_map(agent).collect()
    }

    #[test]
    fn is_off_until_turned_on_and_runs_nothing_before() {
        let mut p = page(json!({}));
        assert!(!p.config().reflow.enabled);
        assert!(p.config().reflow.voice, "listens once it is on");
        assert_eq!(checks(&p), []);
        let off = p.h.text_rects("Off")[0];
        p.click(egui::pos2(off.right() + 12.0 + 21.0, off.center().y));
        settle(&mut p);
        assert!(p.config().reflow.enabled);
        assert_eq!(checks(&p), [ReflowAgent::Codex]);
    }

    #[test]
    fn says_what_keeps_an_agent_from_working() {
        let mut p = PageHarness::new(
            PageId::Reflow,
            json!({ "general": { "onboarded": true }, "reflow": { "enabled": true } }),
        );
        let problem = "Codex is signed out";
        p.backend.respond_with(move |request| match request {
            Request::ReflowCheck(_) => Some(flow_core::protocol::settings::Reply::ok(&ReflowStatus {
                problem: Some(problem.into()),
                ..ReflowStatus::default()
            })),
            _ => None,
        });
        settle(&mut p);
        assert!(p.h.shows(problem));
        let again = p.h.text_rect("Check again").unwrap();
        p.click(again.center());
        settle(&mut p);
        assert_eq!(checks(&p).len(), 2);
    }

    #[test]
    fn a_local_model_has_an_address_instead_of_a_program() {
        let p = page(json!({ "agent": "local" }));
        assert!(p.h.shows("Server address") && !p.h.shows("Program"));
        let p = page(json!({}));
        assert!(!p.h.shows("Server address") && p.h.shows("Program"));
        assert_eq!(validate_url("http://localhost:1/v1"), None);
        assert!(validate_url("localhost:1").is_some());
    }

    #[test]
    fn web_search_is_offered_where_it_can_be_the_only_tool() {
        let reasons = [
            "Not available with a local model.",
            "Not available with Antigravity: it cannot be allowed to search and nothing else.",
        ];
        for (agent, reason) in [("claude", None), ("opencode", None), ("local", Some(0)), ("antigravity", Some(1))] {
            let p = page(json!({ "agent": agent, "web_search": true }));
            assert_eq!(reasons.iter().position(|text| p.h.shows(text)), reason, "{agent}");
        }
        assert!(!page(json!({})).config().reflow.web_search, "off by default");
    }

    #[test]
    fn lists_the_default_the_agents_models_and_an_unknown_one_from_the_file() {
        let model = flow_core::protocol::settings::ReflowModel { id: "a-1".into(), name: "A 1".into() };
        let status = ReflowStatus { models: vec![model], ..ReflowStatus::default() };
        let labels = |current: &str| -> Vec<String> {
            model_options(&status, current).into_iter().map(|option| option.label).collect()
        };
        assert_eq!(labels(""), ["Default", "A 1"]);
        assert_eq!(labels("a-1"), ["Default", "A 1"]);
        assert_eq!(labels("b-2"), ["Default", "A 1", "b-2"]);
    }

    #[test]
    fn warns_about_a_shortcut_that_is_taken() {
        let raw = json!({ "general": { "onboarded": true }, "hotkeys": { "reflow": "Ctrl+Win" } });
        let mut p = PageHarness::new(PageId::Reflow, raw);
        settle(&mut p);
        assert!(p.h.shows("Same keys as Hold to talk. Only one of them can respond, so change one."));
    }
}
