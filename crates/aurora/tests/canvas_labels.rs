//! Where the workflow canvas puts the labels of its links. The functions are
//! taken out of the page script and run with Node; without Node on this
//! machine nothing is checked.

use std::process::Command;

const CHECK: &str = r#"
const CARD_W = 200, CARD_H = 72;
function check(what, ok) { if (!ok) { throw new Error(what); } }
function apart(labels, taken, cards) {
  labels.forEach((a, i) => taken.forEach((b, j) => {
    check('label ' + i + ' covers box ' + j, j === i + cards || !overlaps(a, b));
  }));
}

// Six links between the same two cards, all wanting the same few places.
const stacked = [{ x: 0, y: 0, w: 200, h: 72 }, { x: 0, y: 160, w: 200, h: 72 }];
let taken = stacked.slice();
for (let i = 0; i < 6; i++) {
  placeLabel({ w: 180, h: 30 }, [[100, 116], [100, 100], [100, 132]], taken);
}
check('not every label was placed', taken.length === 8);
apart(taken.slice(2), taken, 2);
// A free spot on the arrow is used as it is.
const alone = placeLabel({ w: 180, h: 30 }, [[600, 600]], taken);
check('moved without need', alone[0] === 600 && alone[1] === 600);

// Three links between two cards in neighbouring rows, two one way and one
// back, also with the cards a little out of line: each label touches its own
// arrow and covers nothing.
for (const shift of [-60, 0, 60]) {
  for (const w of [150, 230, 290]) {
    // 200 apart, as the automatic layout places two rows.
    const a = [100, 276], b = [100 + shift, 476];
    const cards = [a, b].map(c => ({ x: c[0] - 100, y: c[1] - 36, w: 200, h: 72 }));
    taken = cards.slice();
    const size = { w: w, h: 32 };
    [[a, b], [a, b], [b, a]].forEach((ends, k) => {
      const curve = bentCurve(ends[0], ends[1], a, b, (k - 1) * 110);
      const label = placeLabel(size, curveSpots(curve, size), taken);
      const trail = [];
      for (let t = 0; t <= 100; t++) { trail.push(curvePoint(curve, t / 100)); }
      const gap = nearest(label, size, trail).gap;
      check('label ' + k + ' is ' + gap + ' from its arrow (shift ' + shift + ', width ' + w + ')', gap <= 12);
    });
    apart(taken.slice(2), taken, 2);
  }
}
"#;

/// The text of the function `name`, which is indented by two spaces.
fn function<'a>(script: &'a str, name: &str) -> &'a str {
    let from = script.find(&format!("  function {name}(")).unwrap();
    let length = script[from..].find("\n  }\n").unwrap();
    &script[from..from + length + 5]
}

#[test]
fn labels_stay_by_their_arrows_and_cover_nothing() {
    let script = include_str!("../assets/app.js").replace("\r\n", "\n");
    let functions: String = [
        "overlaps",
        "placeLabel",
        "border",
        "bentCurve",
        "curvePoint",
        "curveSpots",
        "nearest",
    ]
    .iter()
    .map(|name| function(&script, name))
    .collect();
    let program = format!("{functions}{CHECK}");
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
