//! Turns a recording into a recipe: steps with blanks and a success check. All
//! of this is local. The model may only name things and point at blanks; it can
//! not add, remove, reorder or change what a step does.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Event, Field, Place, TERMINALS};
use crate::{control::success, uia::clean};

pub const VERSION: u32 = 1;
const MAX_STEPS: usize = 200;
/// Windows' own defaults for a double-click.
const DOUBLE_MS: u64 = 500;
const DOUBLE_PX: i32 = 6;
const DRAG_PX: i32 = 8;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub params: Vec<Param>,
    pub steps: Vec<Step>,
    /// What proves it worked, as `check_result` takes it.
    #[serde(default)]
    pub check: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub example: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Text,
    Number,
    Date,
    File,
    Choice,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub label: String,
    #[serde(rename = "do")]
    pub act: Act,
    /// Picture from the recording, for the review page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Act {
    /// Bring this app to the front, or start it.
    Open {
        app: String,
        window: Option<String>,
    },
    Click {
        target: Target,
        button: String,
        count: u8,
    },
    Drag {
        from: Target,
        to: Target,
        button: String,
    },
    Scroll {
        target: Target,
        notches: i32,
    },
    /// `{vendor}` is a blank; `{{` and `}}` are literal braces.
    Text(String),
    /// You type this one yourself.
    Secret,
    Key(Vec<String>),
}

/// How to find a control again, best way first: its Windows identity, then a
/// description, then the same spot in a window of about the same size.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Target {
    pub app: Option<String>,
    pub window: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub query: String,
    /// From 0 to 1 inside the window.
    pub point: Option<[f64; 2]>,
    pub size: Option<[i64; 2]>,
}

fn target(place: &Place, field: Option<&Field>, at: [i32; 2]) -> Target {
    let field = field.cloned().unwrap_or_default();
    let mut query = match (&field.name, &field.kind) {
        (Some(name), Some(kind)) => format!("{name} {kind}"),
        (Some(name), None) => name.clone(),
        (None, Some(kind)) => format!("the {kind}"),
        (None, None) => "the same spot".into(),
    };
    if let Some(window) = &place.window {
        query = format!("{query} in the window {window}");
    }
    let area = place.area.filter(|[_, _, w, h]| *w > 0 && *h > 0);
    Target {
        app: place.app.clone(),
        window: place.window.clone(),
        id: field.id,
        name: field.name,
        kind: field.kind,
        query,
        point: area.map(|[x, y, w, h]| {
            let part = |at: i32, from: i64, size: i64| {
                let part = (i64::from(at) - from) as f64 / size as f64;
                (part * 10_000.).round() / 10_000.
            };
            [part(at[0], x, w), part(at[1], y, h)]
        }),
        size: area.map(|[_, _, w, h]| [w, h]),
    }
}

/// The taskbar, Start and Search: how an app was reached, not the task itself.
fn shell(place: &Place) -> bool {
    let app = place.app.as_deref().unwrap_or_default().to_lowercase();
    match app.trim_end_matches(".exe") {
        "searchhost" | "startmenuexperiencehost" | "shellexperiencehost" => true,
        "explorer" => place.window.is_none(),
        _ => false,
    }
}

fn terminal(place: &Place) -> bool {
    let app = place.app.as_deref().unwrap_or_default().to_lowercase();
    TERMINALS.contains(&app.trim_end_matches(".exe"))
}

fn place_of(event: &Event) -> Option<&Place> {
    match event {
        Event::Down { place, .. } | Event::Key { place, .. } | Event::Text { place, .. } => {
            Some(place)
        }
        _ => None,
    }
}

/// Starting and stopping from a terminal is not part of the task.
fn trim(events: &[Event]) -> &[Event] {
    let task = |event: &Event| place_of(event).is_some_and(|place| !terminal(place));
    let Some(first) = events.iter().position(task) else {
        return &[];
    };
    let last = events.iter().rposition(task).unwrap_or(first);
    // Keep the release that belongs to a last click.
    let end = events[last + 1..]
        .iter()
        .position(|event| place_of(event).is_some())
        .map_or(events.len(), |next| last + 1 + next);
    &events[first..end]
}

fn far(a: [i32; 2], b: [i32; 2], limit: i32) -> bool {
    (a[0] - b[0]).abs() >= limit || (a[1] - b[1]).abs() >= limit
}

/// The steps of a recording, in order.
pub fn compile(events: &[Event]) -> Vec<Step> {
    let events = trim(events);
    let mut steps: Vec<Step> = Vec::new();
    // Where the current app's steps started, and whether it is the shell.
    let mut here: Option<(Option<String>, usize, bool)> = None;
    let mut last_click: Option<(u64, [i32; 2], String)> = None;
    let mut last_place = Place::default();
    for (index, event) in events.iter().enumerate() {
        if let Some(place) = place_of(event) {
            if here.as_ref().is_none_or(|(app, ..)| *app != place.app) {
                if let Some((_, from, true)) = here {
                    steps.truncate(from);
                }
                here = Some((place.app.clone(), steps.len(), shell(place)));
                last_click = None;
                if let Some(app) = &place.app
                    && !shell(place)
                {
                    steps.push(step(
                        Act::Open {
                            app: app.clone(),
                            window: place.window.clone(),
                        },
                        None,
                    ));
                }
            }
            last_place = place.clone();
        }
        match event {
            Event::Down {
                ms,
                button,
                at,
                place,
                field,
                frame,
            } => {
                let up = events[index + 1..].iter().find_map(|e| match e {
                    Event::Up { button: b, at, .. } if b == button => Some(*at),
                    _ => None,
                });
                let from = target(place, field.as_ref(), *at);
                if let Some(up) = up
                    && far(*at, up, DRAG_PX)
                {
                    last_click = None;
                    let act = Act::Drag {
                        from,
                        // Only where it was dropped is known, not on what.
                        to: target(place, None, up),
                        button: button.clone(),
                    };
                    steps.push(step(act, Some(frame)));
                    continue;
                }
                let again = last_click.as_ref().is_some_and(|(then, spot, b)| {
                    ms.saturating_sub(*then) <= DOUBLE_MS
                        && !far(*spot, *at, DOUBLE_PX)
                        && b == button
                });
                last_click = Some((*ms, *at, button.clone()));
                if again
                    && let Some(Step {
                        act: Act::Click { count, .. },
                        ..
                    }) = steps.last_mut()
                    && *count < 3
                {
                    *count += 1;
                    continue;
                }
                let act = Act::Click {
                    target: from,
                    button: button.clone(),
                    count: 1,
                };
                steps.push(step(act, Some(frame)));
            }
            Event::Scroll { delta, at, .. } => {
                if let Some(Step {
                    act: Act::Scroll { notches, .. },
                    ..
                }) = steps.last_mut()
                {
                    // Raw units until the end, because touchpads send fractions.
                    *notches += delta;
                    continue;
                }
                let act = Act::Scroll {
                    target: target(&last_place, None, *at),
                    notches: *delta,
                };
                steps.push(step(act, None));
            }
            Event::Key { keys, .. } => steps.push(step(Act::Key(keys.clone()), None)),
            Event::Text { text, .. } => {
                let act = text
                    .as_ref()
                    .map_or(Act::Secret, |text| Act::Text(literal(text)));
                steps.push(step(act, None));
            }
            Event::Start { .. } | Event::Up { .. } => {}
        }
    }
    steps.retain_mut(|step| {
        if let Act::Scroll { notches, .. } = &mut step.act {
            *notches = (f64::from(*notches) / 120.).round() as i32;
            return *notches != 0;
        }
        true
    });
    steps
}

fn step(act: Act, frame: Option<&String>) -> Step {
    Step {
        label: label(&act),
        act,
        frame: frame.cloned(),
    }
}

fn label(act: &Act) -> String {
    match act {
        Act::Open { app, .. } => format!("Open {app}"),
        Act::Click { target, count, .. } if *count > 1 => format!("Double-click {}", target.query),
        Act::Click { target, button, .. } if button != "left" => {
            format!("Click {} with the {button} button", target.query)
        }
        Act::Click { target, .. } => format!("Click {}", target.query),
        Act::Drag { from, .. } => format!("Drag {}", from.query),
        Act::Scroll { notches, .. } if *notches > 0 => "Scroll up".into(),
        Act::Scroll { .. } => "Scroll down".into(),
        Act::Text(_) => "Type text".into(),
        Act::Secret => "You type this yourself".into(),
        Act::Key(keys) => format!("Press {}", keys.join("+")),
    }
}

fn literal(text: &str) -> String {
    text.replace('{', "{{").replace('}', "}}")
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Plain(String),
    Blank(String),
}

fn parts(template: &str) -> Result<Vec<Part>, String> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.peek() == Some(&c) => {
                chars.next();
                plain.push(c);
            }
            '{' => {
                let name: String = chars.by_ref().take_while(|c| *c != '}').collect();
                if !slug(&name) {
                    return Err(format!(
                        "\"{{{name}\" is not a blank; write {{{{ for a brace"
                    ));
                }
                if !plain.is_empty() {
                    out.push(Part::Plain(std::mem::take(&mut plain)));
                }
                out.push(Part::Blank(name));
            }
            '}' => return Err("Write }} for a brace".into()),
            c => plain.push(c),
        }
    }
    if !plain.is_empty() {
        out.push(Part::Plain(plain));
    }
    Ok(out)
}

/// `template` with its blanks filled in. Values are used as they are.
pub fn fill(
    template: &str,
    values: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    parts(template)?
        .into_iter()
        .map(|part| match part {
            Part::Plain(text) => Ok(text),
            Part::Blank(name) => values
                .get(&name)
                .cloned()
                .ok_or_else(|| format!("The blank {name} has no value")),
        })
        .collect()
}

/// One value for a blank. A line break would press Enter in most apps.
pub fn usable(value: &str) -> Result<(), String> {
    if value.trim().is_empty() || value.chars().count() > 1000 {
        return Err("A value needs 1 to 1000 characters".into());
    }
    if value.chars().any(char::is_control) {
        return Err("A value can't contain line breaks or tabs".into());
    }
    Ok(())
}

fn template(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Plain(text) => literal(text),
            Part::Blank(name) => format!("{{{name}}}"),
        })
        .collect()
}

/// Turns the first `example` in `text` into the blank `name`.
fn blank(text: &mut String, name: &str, example: &str) -> Result<(), String> {
    let mut all = parts(text)?;
    let found = all.iter().enumerate().find_map(|(i, part)| match part {
        Part::Plain(plain) => plain.find(example).map(|at| (i, at, plain.clone())),
        Part::Blank(_) => None,
    });
    let (i, at, plain) = found
        .filter(|_| !example.is_empty())
        .ok_or_else(|| format!("The example for {name} is not in that step"))?;
    let new = [
        Part::Plain(plain[..at].into()),
        Part::Blank(name.into()),
        Part::Plain(plain[at + example.len()..].into()),
    ];
    all.splice(
        i..=i,
        new.into_iter().filter(|p| *p != Part::Plain(String::new())),
    );
    *text = template(&all);
    Ok(())
}

/// Blank names: lowercase words joined by underscores.
fn slug(name: &str) -> bool {
    (1..=30).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The file name for a recipe called `name`.
pub fn file_name(name: &str) -> String {
    let words: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    words.join("-")
}

impl Recipe {
    pub fn new(name: String, steps: Vec<Step>) -> Self {
        Self {
            version: VERSION,
            name,
            purpose: String::new(),
            params: Vec::new(),
            steps,
            check: None,
        }
    }

    /// Run on every load, because the file may have been edited.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!("Version {} is not supported", self.version));
        }
        if file_name(&self.name).is_empty() || clean(&self.name).as_ref() != Some(&self.name) {
            return Err("The name needs letters or digits, 60 characters at most".into());
        }
        if self.steps.is_empty() || self.steps.len() > MAX_STEPS {
            return Err(format!("A recipe has 1 to {MAX_STEPS} steps"));
        }
        let mut names = BTreeSet::new();
        for param in &self.params {
            if !slug(&param.name) || !names.insert(param.name.as_str()) {
                return Err(format!("\"{}\" is not a usable blank name", param.name));
            }
        }
        let mut used = BTreeSet::new();
        let blanks = |text: &str, used: &mut BTreeSet<String>| {
            for part in parts(text)? {
                if let Part::Blank(name) = part {
                    if !names.contains(name.as_str()) {
                        return Err(format!("The blank {name} is not in params"));
                    }
                    used.insert(name);
                }
            }
            Ok(())
        };
        for (index, step) in self.steps.iter().enumerate() {
            let fine = match &step.act {
                Act::Text(text) => blanks(text, &mut used),
                Act::Open { app, .. } => crate::trust_advice::clean_name(app)
                    .map(|_| ())
                    .ok_or("the app must be a plain program name".into()),
                Act::Click { button, count, .. }
                    if !(1..=3).contains(count)
                        || !["left", "right", "middle"].contains(&button.as_str()) =>
                {
                    Err("unknown kind of click".into())
                }
                Act::Key(keys)
                    if keys.is_empty() || keys.iter().any(|k| k.is_empty() || k.len() > 16) =>
                {
                    Err("unknown key".into())
                }
                _ => Ok(()),
            };
            fine.map_err(|e| format!("Step {}: {e}", index + 1))?;
        }
        if let Some(check) = &self.check {
            // A blank only the check mentions would never be typed.
            blanks(check, &mut BTreeSet::new())?;
            success::parse(check).map_err(|e| format!("Check: {e}"))?;
        }
        match names.iter().find(|name| !used.contains(**name)) {
            Some(name) => Err(format!("The blank {name} is not used in any step")),
            None => Ok(()),
        }
    }

    /// Applies the model's draft, all of it or nothing.
    pub fn apply(&mut self, reply: &str) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Draft {
            name: String,
            purpose: String,
            labels: Vec<String>,
            params: Vec<Blank>,
            check: Option<String>,
        }
        #[derive(Deserialize)]
        struct Blank {
            #[serde(flatten)]
            param: Param,
            steps: Vec<usize>,
        }
        let json = reply
            .find('{')
            .zip(reply.rfind('}'))
            .and_then(|(from, to)| reply.get(from..=to))
            .ok_or("No draft in the reply")?;
        let draft: Draft = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if draft.labels.len() != self.steps.len() {
            return Err("The draft has a different number of steps".into());
        }
        let mut new = self.clone();
        // A name you gave the recording wins.
        if new.name == super::UNTITLED
            && let Some(name) = clean(&draft.name)
        {
            new.name = name;
        }
        new.purpose = clean(&draft.purpose).unwrap_or_default();
        for (step, label) in new.steps.iter_mut().zip(&draft.labels) {
            step.label = clean(label).ok_or("A step has no label")?;
        }
        for Blank { param, steps } in draft.params {
            for number in steps {
                let step = number.checked_sub(1).and_then(|i| new.steps.get_mut(i));
                let Some(Step {
                    act: Act::Text(text),
                    ..
                }) = step
                else {
                    return Err(format!("Step {number} has no text for a blank"));
                };
                blank(text, &param.name, &param.example)?;
            }
            new.params.push(param);
        }
        new.check = draft.check.filter(|check| !check.trim().is_empty());
        new.validate()?;
        *self = new;
        Ok(())
    }

    /// What the model sees: numbered steps as text. No pictures.
    pub fn outline(&self) -> String {
        let lines: Vec<Value> = self
            .steps
            .iter()
            .enumerate()
            .map(|(i, step)| match &step.act {
                Act::Text(text) => {
                    // The model needs the text as typed to quote an example.
                    let plain: String = parts(text)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|part| match part {
                            Part::Plain(text) | Part::Blank(text) => text,
                        })
                        .collect();
                    serde_json::json!({"step": i + 1, "type": plain})
                }
                _ => serde_json::json!({"step": i + 1, "action": step.label}),
            })
            .collect();
        serde_json::json!({"recording": self.name, "steps": lines}).to_string()
    }

    /// The recipe as plain text, for a terminal.
    pub fn listing(&self) -> String {
        let mut out = format!("{}\n", self.name);
        if !self.purpose.is_empty() {
            out.push_str(&format!("{}\n", self.purpose));
        }
        for p in &self.params {
            out.push_str(&format!("Blank {}, for example {}\n", p.name, p.example));
        }
        for (index, step) in self.steps.iter().enumerate() {
            let detail = match &step.act {
                Act::Text(text) => format!("Type {text}"),
                act => label(act),
            };
            out.push_str(&format!("{}. {}: {detail}\n", index + 1, step.label));
        }
        let check = self.check.as_deref().unwrap_or("none");
        out.push_str(&format!("Success check: {check}"));
        out
    }

    /// The review page. Everything from the screen is escaped.
    pub fn page(&self, id: &str) -> String {
        let mut html = String::from(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>DeskDive recipe</title>\
<style>body{font-family:Inter,system-ui,sans-serif;background:#080808;color:#FBFBFB;margin:24px}\
h1{font-size:20px}p,li{font-size:14px;line-height:1.5}.muted{color:#6E7783}\
.step{display:grid;grid-template-columns:minmax(260px,1fr) 2fr;gap:16px;\
border-top:1px solid #2E3745;padding:12px 0}.step img{width:100%;border:1px solid #2E3745;\
border-radius:4px}.blank{background:#F4FF78;color:#080808;border-radius:4px;padding:0 4px}\
.you{color:#F86262}code{color:#D3E4FF}</style></head><body>",
        );
        html.push_str(&format!("<h1>{}</h1>", escape(&self.name)));
        if !self.purpose.is_empty() {
            html.push_str(&format!("<p>{}</p>", escape(&self.purpose)));
        }
        for p in &self.params {
            html.push_str(&format!(
                "<p>Blank <span class=\"blank\">{}</span> ({}), for example {}</p>",
                escape(&p.name),
                format!("{:?}", p.kind).to_lowercase(),
                escape(&p.example)
            ));
        }
        let check = self
            .check
            .as_deref()
            .unwrap_or("none, so it can't tell you if it worked");
        html.push_str(&format!("<p>Success check: {}</p>", escape(check)));
        for (index, step) in self.steps.iter().enumerate() {
            let detail = match &step.act {
                Act::Text(text) => parts(text)
                    .unwrap_or_default()
                    .iter()
                    .map(|part| match part {
                        Part::Plain(text) => escape(text),
                        Part::Blank(name) => {
                            format!("<span class=\"blank\">{}</span>", escape(name))
                        }
                    })
                    .collect(),
                Act::Secret => {
                    "<span class=\"you\">Not recorded. It will stop here for you.</span>".into()
                }
                act => escape(&label(act)),
            };
            let frame = step
                .frame
                .as_ref()
                .filter(|f| {
                    f.strip_suffix(".jpg")
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                })
                .map(|f| format!("<img src=\"{f}\" alt=\"Screen before this step\">"))
                .unwrap_or_default();
            html.push_str(&format!(
                "<div class=\"step\"><div><p><b>{}. {}</b></p><p class=\"muted\">{detail}</p></div>\
<div>{frame}</div></div>",
                index + 1,
                escape(&step.label)
            ));
        }
        html.push_str(&format!(
            "<p>To keep it: <code>deskdive teach accept {0}</code>. To change it first, edit \
draft.json next to this page. To delete it: <code>deskdive teach discard {0}</code>.</p></body></html>",
            escape(id)
        ));
        html
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(app: &str, window: Option<&str>) -> Place {
        Place {
            app: Some(app.into()),
            window: window.map(Into::into),
            area: Some([100, 100, 1000, 500]),
        }
    }

    fn notepad() -> Place {
        at("Notepad.exe", Some("Untitled"))
    }

    fn down(ms: u64, x: i32, place: Place) -> [Event; 2] {
        let field = Field {
            name: Some("Save".into()),
            kind: Some("button".into()),
            ..Default::default()
        };
        [
            Event::Down {
                ms,
                button: "left".into(),
                at: [x, 150],
                place,
                field: Some(field),
                frame: "1.jpg".into(),
            },
            Event::Up {
                ms: ms + 50,
                button: "left".into(),
                at: [x, 150],
            },
        ]
    }

    fn text(text: Option<&str>, place: Place) -> Event {
        Event::Text {
            ms: 0,
            text: text.map(Into::into),
            place,
            field: None,
        }
    }

    fn key(name: &str, place: Place) -> Event {
        Event::Key {
            ms: 0,
            keys: vec![name.into()],
            place,
        }
    }

    fn sample() -> Recipe {
        let steps = compile(&[
            text(Some("Acme {x} paid 42.10"), notepad()),
            key("Enter", notepad()),
            text(None, notepad()),
        ]);
        Recipe::new(crate::teach::UNTITLED.into(), steps)
    }

    #[test]
    fn a_recording_becomes_clean_steps() {
        let shell = || at("explorer.exe", None);
        let terminal = || at("WindowsTerminal.exe", Some("Terminal"));
        let mut events = vec![Event::Start {
            version: 1,
            name: "t".into(),
        }];
        events.extend(down(0, 200, terminal()));
        events.extend(down(1000, 300, shell()));
        events.extend(down(2000, 600, notepad()));
        events.extend(down(2200, 602, notepad()));
        events.extend(down(4000, 600, notepad()));
        for delta in [-120, -60, -60] {
            events.push(Event::Scroll {
                ms: 5000,
                delta,
                at: [600, 150],
            });
        }
        events.push(text(None, notepad()));
        events.push(text(None, terminal()));
        let acts: Vec<Act> = compile(&events).into_iter().map(|s| s.act).collect();
        assert!(matches!(&acts[0], Act::Open { app, .. } if app == "Notepad.exe"));
        let Act::Click { target, count, .. } = &acts[1] else {
            panic!("{acts:?}");
        };
        assert_eq!((*count, target.point), (2, Some([0.5, 0.1])));
        assert_eq!(target.query, "Save button in the window Untitled");
        assert!(matches!(&acts[2], Act::Click { count: 1, .. }));
        assert!(matches!(&acts[3], Act::Scroll { notches: -2, .. }));
        assert_eq!(acts[4..], [Act::Secret]);
    }

    #[test]
    fn blanks_are_filled_with_plain_values() {
        let values = [("a".to_owned(), "{b}".to_owned())].into();
        assert_eq!(fill("{{x}} {a}!", &values), Ok("{x} {b}!".into()));
        assert!(fill("{b}", &values).is_err());
        usable("Acme & Co. {1}").unwrap();
        for bad in ["", "  ", "a\nb", "a\tb", "a\u{8}"] {
            assert!(usable(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_moved_press_is_a_drag() {
        let mut events = down(0, 200, notepad());
        if let Event::Up { at, .. } = &mut events[1] {
            at[0] = 700;
        }
        let steps = compile(&events);
        assert!(
            matches!(&steps[1].act, Act::Drag { to, .. } if to.point == Some([0.6, 0.1])),
            "{steps:?}"
        );
    }

    #[test]
    fn a_draft_can_only_name_things_and_point_at_blanks() {
        let good = r#"Here: {"name":"Log expense","purpose":"Logs it","labels":["Open","Type","Enter","You"],
            "params":[{"name":"vendor","type":"text","example":"Acme","steps":[2]},
                      {"name":"amount","type":"number","example":"42.10","steps":[2]}],
            "check":"window: {vendor}"}"#;
        let mut recipe = sample();
        recipe.apply(good).unwrap();
        assert_eq!(recipe.name, "Log expense");
        assert_eq!(
            recipe.steps[1].act,
            Act::Text("{vendor} {{x}} paid {amount}".into())
        );
        let saved = serde_json::to_string(&recipe).unwrap();
        assert_eq!(serde_json::from_str::<Recipe>(&saved).unwrap(), recipe);

        for (from, to) in [
            (r#""Open","Type""#, r#""Open","Extra","Type""#),
            (r#""steps":[2]},"#, r#""steps":[3]},"#),
            (r#""steps":[2]},"#, r#""steps":[4]},"#),
            (r#""steps":[2]},"#, r#""steps":[0]},"#),
            (r#""steps":[2]},"#, r#""steps":[]},"#),
            (r#""example":"Acme""#, r#""example":"Other""#),
            (r#""name":"amount""#, r#""name":"vendor""#),
            (r#"window: {vendor}"#, r#"window: {other}"#),
            (r#"window: {vendor}"#, r#"delete: x"#),
        ] {
            let bad = good.replacen(from, to, 1);
            assert_ne!(bad, good);
            let mut recipe = sample();
            assert!(recipe.apply(&bad).is_err(), "{bad}");
            assert_eq!(recipe, sample());
        }
    }

    #[test]
    fn edited_files_are_checked_and_pages_are_escaped() {
        let mut recipe = sample();
        recipe.validate().unwrap();
        recipe.steps[1].label = "<script>".into();
        recipe.steps[1].frame = Some("../x.jpg\" onerror=\"".into());
        let page = recipe.page("id");
        assert!(!page.contains("<script>") && !page.contains("onerror"));
        recipe.steps[0].act = Act::Open {
            app: r"C:\x\evil.exe".into(),
            window: None,
        };
        assert!(recipe.validate().is_err());
        assert_eq!(file_name("  Log: my/Expense "), "log-my-expense");
        assert_eq!(file_name("../.."), "");
    }
}
