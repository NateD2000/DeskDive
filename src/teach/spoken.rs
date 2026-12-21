//! Fork (O2, part 4): Teach from the bar. A few exact phrases, typed or
//! dictated there, start the same commands as the terminal does. Only the
//! bar's own editor gets here, never an agent or another program.
// shortcut: blanks are matched by name, without a model; ask the brain to sort
// them if people do not say the names.
use super::recipe::Recipe;

#[derive(Debug, PartialEq)]
pub(crate) enum Ask {
    Watch(Option<String>),
    Done,
    Draft,
    Accept,
    /// The recipe's file name, and `blank=value` pairs.
    Run(String, Vec<String>),
}

/// A word without its punctuation, for comparing.
fn plain(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn split(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_alphanumeric())
        .map(plain)
        .filter(|word| !word.is_empty())
        .collect()
}

/// What `text` asks for. None means it is an ordinary command.
pub(crate) fn parse(text: &str, recording: bool, recipes: &[(String, Recipe)]) -> Option<Ask> {
    let text = text.trim().trim_end_matches(['.', '!']);
    let words: Vec<&str> = text.split_whitespace().collect();
    let said: Vec<String> = words.iter().map(|word| plain(word)).collect();
    let said: Vec<&str> = said.iter().map(String::as_str).collect();
    match said.as_slice() {
        ["done" | "stop"] | ["stop", "watching" | "teaching" | "recording"] if recording => {
            Some(Ask::Done)
        }
        ["watch", "me"] => Some(Ask::Watch(None)),
        ["watch", "me", "do", _, ..] => Some(Ask::Watch(Some(words[3..].join(" ")))),
        ["make", "a" | "the", "recipe"] => Some(Ask::Draft),
        ["save", "the", "recipe"] => Some(Ask::Accept),
        ["run", rest @ ..] => {
            let (name, file, recipe) = recipes
                .iter()
                .map(|(file, recipe)| (split(&recipe.name), file, recipe))
                .filter(|(name, ..)| !name.is_empty() && rest.starts_with_words(name))
                .max_by_key(|(name, ..)| name.len())?;
            let from = 1 + name.len();
            let set = blanks(&words[from..], &said[from..], recipe)?;
            Some(Ask::Run(file.clone(), set))
        }
        _ => None,
    }
}

trait StartsWithWords {
    fn starts_with_words(&self, words: &[String]) -> bool;
}

impl StartsWithWords for [&str] {
    fn starts_with_words(&self, words: &[String]) -> bool {
        self.len() >= words.len() && self.iter().zip(words).all(|(a, b)| a == b)
    }
}

/// "with vendor Acme, amount 42.10" as pairs. None when it does not fit the
/// recipe, so "run backup of my photos" stays an ordinary command.
fn blanks(words: &[&str], said: &[&str], recipe: &Recipe) -> Option<Vec<String>> {
    let names: Vec<(Vec<String>, &str)> = recipe
        .params
        .iter()
        .map(|param| (split(&param.name), param.name.as_str()))
        .collect();
    let mut found: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let next = names
            .iter()
            .filter(|(name, blank)| {
                said[at..].starts_with_words(name) && !found.iter().any(|(seen, _)| seen == blank)
            })
            .max_by_key(|(name, _)| name.len());
        if let Some((name, blank)) = next {
            // The "and" before this blank belongs to neither.
            if let Some((_, value)) = found.last_mut()
                && value.len() > 1
                && value.last().is_some_and(|word| plain(word) == "and")
            {
                value.pop();
            }
            found.push((blank, Vec::new()));
            at += name.len();
            continue;
        }
        match found.last_mut() {
            Some((_, value)) => {
                if !(value.is_empty() && matches!(said[at], "is" | "")) {
                    value.push(words[at]);
                }
            }
            None if matches!(said[at], "with" | "and" | "") => {}
            None => return None,
        }
        at += 1;
    }
    Some(
        found
            .into_iter()
            .map(|(blank, value)| (blank, value.join(" ")))
            .map(|(blank, value)| (blank, value.trim_end_matches([',', ';']).to_owned()))
            // A blank without a value is asked for before the first step.
            .filter(|(_, value)| !value.is_empty())
            .map(|(blank, value)| format!("{blank}={value}"))
            .collect(),
    )
}

/// One argument the way Windows programs split a command line.
#[cfg(any(windows, test))]
fn quoted(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '"' {
            out.push_str(&"\\".repeat(slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        out.push(c);
    }
    out.push_str(&"\\".repeat(slashes));
    out.push('"');
    out
}

/// Does what `text` asks, if it is about Teach. Returns what to tell the person.
#[cfg(windows)]
pub(crate) fn act(text: &str) -> Option<Result<String, String>> {
    use super::{capture, enabled, load_recipe, recipe_files, root};
    if !enabled() {
        return None;
    }
    let root = root().ok()?;
    let recipes: Vec<(String, Recipe)> = recipe_files(&root.with_file_name("recipes"))
        .into_iter()
        .filter_map(|path| {
            let file = path.file_stem()?.to_str()?.to_owned();
            Some((file, load_recipe(&path).ok()?))
        })
        .collect();
    let recording = capture::recording();
    let ask = parse(text, recording, &recipes)?;
    let (args, hidden, say): (Vec<String>, bool, String) = match ask {
        Ask::Done => {
            return Some(if capture::stop() {
                Ok("I stopped watching. Say make a recipe to turn it into one.".into())
            } else {
                Err("Teach is not recording".into())
            });
        }
        Ask::Watch(_) if recording => return Some(Err("Teach is already recording".into())),
        Ask::Watch(name) => {
            let mut args = vec!["teach".into(), "start".into(), "--".into()];
            args.extend(name);
            // The red badge shows that it is recording.
            let say = "I'm watching. Open this bar and say done when you finish.";
            (args, true, say.into())
        }
        Ask::Draft => (
            vec!["--hold".into(), "teach".into(), "draft".into()],
            false,
            "I'm writing the recipe. Check the page that opens, then say save the recipe.".into(),
        ),
        Ask::Accept => {
            let Some(id) = crate::telemetry::timeline::latest(&root) else {
                return Some(Err("No recordings yet".into()));
            };
            let args = ["--hold", "teach", "accept", &id.to_string()];
            (args.map(Into::into).into(), false, String::new())
        }
        Ask::Run(name, set) => {
            let say = format!("Running {}.", name.replace('-', " "));
            let mut args: Vec<String> = vec!["--hold".into(), "recipe".into(), "run".into()];
            args.extend(set.into_iter().map(|pair| format!("--set={pair}")));
            args.extend(["--".into(), name]);
            (args, false, say)
        }
    };
    let line: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
    Some(if crate::overlay::launch_self(&line.join(" "), hidden) {
        Ok(say)
    } else {
        Err("Could not start Teach".into())
    })
}

#[cfg(not(windows))]
pub(crate) fn act(_: &str) -> Option<Result<String, String>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teach::recipe::{Kind, Param};

    fn recipe(name: &str, blanks: &[&str]) -> (String, Recipe) {
        let mut recipe = Recipe::new(name.into(), Vec::new());
        recipe.params = blanks
            .iter()
            .map(|name| Param {
                name: (*name).into(),
                kind: Kind::Text,
                example: "x".into(),
            })
            .collect();
        (super::super::recipe::file_name(name), recipe)
    }

    #[test]
    fn only_exact_phrases_are_about_teach() {
        let ask = |text, recording| parse(text, recording, &[]);
        assert_eq!(ask("Watch me.", false), Some(Ask::Watch(None)));
        assert_eq!(
            ask("watch me do Expense entry", false),
            Some(Ask::Watch(Some("Expense entry".into())))
        );
        assert_eq!(ask("Done!", true), Some(Ask::Done));
        assert_eq!(ask("Make a recipe.", false), Some(Ask::Draft));
        assert_eq!(ask("save the recipe", false), Some(Ask::Accept));
        for other in [
            "done",
            "stop",
            "",
            "run",
            "run notepad",
            "make a recipe for soup",
            "watch me play chess",
        ] {
            assert_eq!(ask(other, false), None, "{other}");
        }
    }

    #[test]
    fn a_run_takes_its_blanks_by_name() {
        let recipes = [
            recipe("Expense", &[]),
            recipe("Expense entry", &["vendor", "amount", "due_date"]),
        ];
        let run = |text| match parse(text, false, &recipes)? {
            Ask::Run(name, set) => Some((name, set)),
            other => panic!("{other:?}"),
        };
        let entry = |set: &[&str]| {
            let set = set.iter().map(|s| (*s).to_owned()).collect();
            Some(("expense-entry".to_owned(), set))
        };
        assert_eq!(
            run("Run expense entry, vendor Acme & Sons, amount 42.10."),
            entry(&["vendor=Acme & Sons", "amount=42.10"])
        );
        assert_eq!(
            run("run expense entry with due date is May 3 and vendor Bed and Bath"),
            entry(&["due_date=May 3", "vendor=Bed and Bath"])
        );
        assert_eq!(run("run expense entry with vendor"), entry(&[]));
        assert_eq!(run("run expense"), Some(("expense".into(), vec![])));
        assert_eq!(run("run expense entry faster"), None);
        assert_eq!(run("run expense reports"), None);
    }

    #[test]
    fn arguments_cannot_break_out_of_their_quotes() {
        assert_eq!(quoted("a b"), r#""a b""#);
        assert_eq!(quoted(r#"a" --x"#), r#""a\" --x""#);
        assert_eq!(quoted(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quoted(r"C:\x\"), r#""C:\x\\""#);
    }
}
