//! Where the workflow canvas puts the labels of its links. The two functions
//! are taken out of the page script and run with Node; without Node on this
//! machine nothing is checked.

use std::process::Command;

const CHECK: &str = r#"
// Six links between the same two cards, all wanting the same few places.
const cards = [{ x: 0, y: 0, w: 200, h: 72 }, { x: 0, y: 160, w: 200, h: 72 }];
const taken = cards.slice();
const size = { w: 180, h: 30 };
for (let i = 0; i < 6; i++) {
  placeLabel(size, [[100, 116], [100, 100], [100, 132]], taken);
}
const labels = taken.slice(cards.length);
if (labels.length !== 6) { throw new Error('not every label was placed'); }
labels.forEach((a, i) => taken.forEach((b, j) => {
  if (j !== i + cards.length && overlaps(a, b)) {
    throw new Error('label ' + i + ' covers box ' + j);
  }
}));
// A free spot on the arrow is used as it is.
const alone = placeLabel(size, [[600, 600]], taken);
if (alone[0] !== 600 || alone[1] !== 600) { throw new Error('moved without need'); }
"#;

/// The text of the function `name`, which is indented by two spaces.
fn function<'a>(script: &'a str, name: &str) -> &'a str {
    let from = script.find(&format!("  function {name}(")).unwrap();
    let length = script[from..].find("\n  }\n").unwrap();
    &script[from..from + length + 5]
}

#[test]
fn labels_cover_neither_cards_nor_each_other() {
    let script = include_str!("../assets/app.js").replace("\r\n", "\n");
    let program = format!(
        "{}{}{CHECK}",
        function(&script, "overlaps"),
        function(&script, "placeLabel")
    );
    let output = match Command::new("node").arg("-e").arg(program).output() {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("Node is not installed: label placement was not checked.");
            return;
        }
        Err(err) => panic!("Node did not start: {err}"),
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
