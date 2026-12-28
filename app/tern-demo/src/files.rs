//! Sample files for Tern's viewers: notes, data, pictures, a board, a
//! notebook, a database and a small site.

use std::{fs, io, path::Path};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// Text files: path below the home, text.
const FILES: &[(&str, &str)] = &[
	("Notes/welcome.md", WELCOME),
	("Data/people.csv", PEOPLE),
	("Data/config.json", CONFIG),
	("Pictures/tern.svg", TERN),
	("Boards/launch.md", BOARD),
	("site/index.html", PAGE),
	("site/style.css", STYLE),
];

const WELCOME: &str = r#"# Welcome

This is the **demo computer**. Its files are real, and they stay on this device.

## Things to open

- `Data/music.db`: a database with three tables and a view
- `Data/people.csv`: a table
- `Boards/launch.md`: a board, kept as Markdown
- `Notebooks/tour.ipynb`: a notebook whose cells run here
- `Pictures/`: a drawing and a picture

## Things to type

| Command | What it does |
| --- | --- |
| `help` | Lists every command |
| `cd site`, then `serve` | Shows the site in a browser |
| `python3` | Runs Python line by line |

```python
def greet(name: str) -> str:
    return f"Hello, {name}!"
```

## How it fits together

```mermaid
flowchart LR
    You --> Shell
    Shell --> Files
    Files --> Viewers
    Viewers --> You
```

- [x] Open this note
- [ ] Change something in it
"#;

const PEOPLE: &str = "\
id,name,city,role,joined,score
1,Ada Moreno,Lisbon,Engineer,2023-02-14,91
2,Ben Okafor,Lagos,Designer,2022-11-03,84
3,Chloe Lind,Oslo,Engineer,2024-01-22,88
4,Dev Patel,Pune,Analyst,2021-07-09,79
5,Elif Kaya,Izmir,Engineer,2023-09-30,95
6,Finn Walsh,Cork,Support,2022-04-18,73
7,Grace Kim,Busan,Designer,2024-05-06,90
8,Hugo Silva,Porto,Analyst,2020-12-01,82
9,Ines Roth,Berlin,Engineer,2021-03-27,87
10,Jonas Berg,Malmo,Support,2023-06-12,76
11,Kira Novak,Zagreb,Manager,2019-10-15,93
12,Liam Chen,Taipei,Engineer,2024-08-19,85
";

const CONFIG: &str = r#"{
  "name": "hello-tern",
  "version": "1.0.0",
  "server": { "host": "127.0.0.1", "port": 8000 },
  "features": { "search": true, "beta": false, "limit": null },
  "languages": ["en", "de", "ja"],
  "retry": { "attempts": 3, "waitSeconds": 1.5 }
}
"#;

const TERN: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 320 200">
  <rect width="320" height="200" fill="#d7ecf7"/>
  <circle cx="258" cy="48" r="22" fill="#ffd166"/>
  <path d="M0 160q40-14 80 0t80 0 80 0 80 0v40H0z" fill="#4a90b8"/>
  <path d="M0 176q40-12 80 0t80 0 80 0 80 0v24H0z" fill="#2f6f94"/>
  <path d="M70 104Q120 84 164 96Q196 100 214 92L200 110Q166 126 126 116Z" fill="#fff"/>
  <path d="M120 100Q104 52 60 34Q120 40 164 98Z" fill="#c3ced6"/>
  <path d="M188 94Q204 82 218 92L206 98Z" fill="#22303a"/>
  <path d="M216 91L240 97L215 98Z" fill="#e4572e"/>
</svg>
"##;

const BOARD: &str = "\
# Launch

## Backlog

- [ ] Translate the site #web
- [ ] Record a short video #marketing \u{1f4c5} 2099-11-20

## Todo

- [ ] Write the release notes #docs
  - [x] Collect the changes
  - [ ] Group them by area
- [ ] Check the page on a small screen #web

## Doing

- [ ] Polish the greeting #ui
  - [x] Say hello
  - [ ] Say goodbye

## Done

- [x] Pick a name
- [x] Draw the bird #design
";

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Hello from the demo computer</title>
  <link rel="stylesheet" href="style.css">
</head>
<body>
  <main>
    <h1>Hello, Tern</h1>
    <p>This page comes from <code>site/index.html</code> on the demo computer. Change it, then reload.</p>
    <button type="button">Count: <span>0</span></button>
  </main>
  <script>
    const count = document.querySelector("span");
    document.querySelector("button").onclick = () => count.textContent++;
  </script>
</body>
</html>
"#;

const STYLE: &str = "\
:root { color-scheme: light dark; }
body { margin: 0; font: 17px/1.5 system-ui, sans-serif; }
main { max-width: 34rem; margin: 0 auto; padding: 4rem 1.5rem; }
h1 { font-size: 2.25rem; line-height: 1.1; }
button { font: inherit; padding: .6rem 1.1rem; border: 0; border-radius: .6rem; background: \
                     #2f6f94; color: #fff; }
";

/// Cells of the notebook: whether each is code, and its text.
const CELLS: &[(bool, &str)] = &[
	(false, "# A short tour\nThese cells run on the demo computer. Run them from top to bottom."),
	(
		true,
		"import math\nradius = 3\nprint(f\"area: {math.pi * radius ** 2:.2f}\")\nmath.sqrt(1764)",
	),
	(false, "## Numbers\nChange the list and run the cell again."),
	(
		true,
		"import statistics\nscores = [91, 84, 88, 79, 95, 73, 90]\nprint(f\"mean \
		 {statistics.mean(scores):.1f}, median {statistics.median(scores)}\")\nsorted(scores)",
	),
	(true, "for score in scores:\n    print(f\"{score} \" + \"#\" * (score // 5))"),
	(false, "## JSON"),
	(
		true,
		"import json\nreport = {\"count\": len(scores), \"best\": \
		 max(scores)}\nprint(json.dumps(report, indent=2))",
	),
];

/// The tables and the view of the music database.
const SCHEMA: &str = "\
CREATE TABLE artists (id INTEGER PRIMARY KEY, name TEXT NOT NULL, country TEXT NOT NULL);
CREATE TABLE albums (
	id INTEGER PRIMARY KEY,
	artist_id INTEGER NOT NULL REFERENCES artists(id),
	title TEXT NOT NULL,
	year INTEGER NOT NULL
);
CREATE TABLE tracks (
	id INTEGER PRIMARY KEY,
	album_id INTEGER NOT NULL REFERENCES albums(id),
	position INTEGER NOT NULL,
	title TEXT NOT NULL,
	seconds INTEGER NOT NULL,
	plays INTEGER NOT NULL
);
CREATE INDEX albums_artist ON albums(artist_id);
CREATE INDEX tracks_album ON tracks(album_id);
CREATE VIEW top_tracks AS
	SELECT tracks.title AS track, albums.title AS album, artists.name AS artist, tracks.plays
	FROM tracks
	JOIN albums ON albums.id = tracks.album_id
	JOIN artists ON artists.id = albums.artist_id
	ORDER BY tracks.plays DESC
	LIMIT 20;
";

/// Invented artists and their countries.
const ARTISTS: &[(&str, &str)] = &[
	("The Paper Harbors", "Portugal"),
	("Night Ferry", "Norway"),
	("Okra Sun", "Nigeria"),
	("Velvet Compass", "Canada"),
	("Quiet Engines", "Germany"),
	("Marigold Static", "India"),
	("Low Tide Choir", "Ireland"),
	("Neon Orchard", "Japan"),
];

/// First words of titles.
const FIRST: &[&str] = &[
	"Silver", "Distant", "Golden", "Hidden", "Broken", "Winter", "Electric", "Slow", "Painted",
	"Northern", "Little",
];

/// Second words of titles.
const SECOND: &[&str] = &[
	"Lights", "Rivers", "Letters", "Signals", "Gardens", "Windows", "Echoes", "Roads", "Feathers",
	"Tides", "Clocks", "Maps", "Lanterns",
];

/// Writes the sample files below `home`.
///
/// # Errors
/// When a file cannot be made.
pub(crate) fn fill(home: &Path) -> io::Result<()> {
	for dir in ["Notes", "Data", "Pictures", "Boards", "Notebooks", "site"] {
		fs::create_dir_all(home.join(dir))?;
	}
	for (path, text) in FILES {
		fs::write(home.join(path), text)?;
	}
	fs::write(home.join("Pictures/sunset.png"), sunset()?)?;
	let mut notebook = serde_json::to_string_pretty(&notebook())?;
	notebook.push('\n');
	fs::write(home.join("Notebooks/tour.ipynb"), notebook)?;
	music(&home.join("Data/music.db")).map_err(io::Error::other)
}

/// The notebook, its cells not run yet.
fn notebook() -> Value {
	let cells: Vec<Value> = CELLS
		.iter()
		.enumerate()
		.map(|(i, (code, text))| {
			let source: Vec<&str> = text.split_inclusive('\n').collect();
			let id = format!("tour-{i}");
			if *code {
				json!({
					"cell_type": "code",
					"execution_count": null,
					"id": id,
					"metadata": {},
					"outputs": [],
					"source": source,
				})
			} else {
				json!({ "cell_type": "markdown", "id": id, "metadata": {}, "source": source })
			}
		})
		.collect();
	json!({
		"cells": cells,
		"metadata": {
			"kernelspec": { "display_name": "Python 3", "language": "python", "name": "python3" },
		},
		"nbformat": 4,
		"nbformat_minor": 5,
	})
}

/// A sun over the sea, as a PNG.
fn sunset() -> io::Result<Vec<u8>> {
	const WIDTH: i32 = 240;
	const HEIGHT: i32 = 160;
	const HORIZON: i32 = 104;
	const SUN: (i32, i32, i32) = (150, 84, 26);
	let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 3) as usize);
	for y in 0..HEIGHT {
		for x in 0..WIDTH {
			let (dx, dy) = (x - SUN.0, y - SUN.1);
			let color = if y >= HORIZON {
				let glint = dx.abs() < 24 - (y - HORIZON) / 4 && y % 6 < 2;
				if glint {
					[255, 196, 120]
				} else {
					[38, 70 - (y - HORIZON) / 2, 110 - (y - HORIZON) / 2]
				}
			} else if dx * dx + dy * dy <= SUN.2 * SUN.2 {
				[255, 224, 140]
			} else {
				[90 + y * 3 / 2, 80 + y * 2 / 3, 140 - y / 3]
			};
			pixels.extend(color.map(|part| part.clamp(0, 255) as u8));
		}
	}
	let mut out = Vec::new();
	let mut encoder = png::Encoder::new(&mut out, WIDTH as u32, HEIGHT as u32);
	encoder.set_color(png::ColorType::Rgb);
	encoder.set_depth(png::BitDepth::Eight);
	let mut writer = encoder.write_header().map_err(io::Error::other)?;
	writer.write_image_data(&pixels).map_err(io::Error::other)?;
	writer.finish().map_err(io::Error::other)?;
	Ok(out)
}

/// Makes the music database at `path`.
fn music(path: &Path) -> rusqlite::Result<()> {
	const ALBUMS: usize = 3;
	const TRACKS: usize = 11;
	let title = |n: usize| format!("{} {}", FIRST[n % FIRST.len()], SECOND[n % SECOND.len()]);
	let mut db = Connection::open(path)?;
	let changes = db.transaction()?;
	changes.execute_batch(SCHEMA)?;
	{
		let mut artists = changes.prepare("INSERT INTO artists VALUES (?1, ?2, ?3)")?;
		let mut albums = changes.prepare("INSERT INTO albums VALUES (?1, ?2, ?3, ?4)")?;
		let mut tracks = changes.prepare("INSERT INTO tracks VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?;
		let (mut album, mut track) = (0, 0);
		for (artist, (name, country)) in ARTISTS.iter().enumerate() {
			artists.execute(params![artist as i64 + 1, name, country])?;
			for nth in 0..ALBUMS {
				album += 1;
				let year = 2008 + (artist * 5 + nth * 4) % 17;
				albums.execute(params![
					album as i64,
					artist as i64 + 1,
					title(album * 5),
					year as i64
				])?;
				for position in 1..=TRACKS {
					track += 1;
					// Scattered but the same on every device.
					let seconds = 140 + track * 37 % 190;
					let plays = track * 7919 % 9973;
					tracks.execute(params![
						track as i64,
						album as i64,
						position as i64,
						title(track * 7 + 3),
						seconds as i64,
						plays as i64
					])?;
				}
			}
		}
	}
	changes.commit()
}
