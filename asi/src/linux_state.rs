//! Four-line host presentation state. Parse independently of playback gates.

#[derive(Debug, PartialEq, Eq)]
pub struct State<'a> {
    pub playing: bool,
    pub title: &'a str,
    pub artist: &'a str,
    pub art: u64,
}

pub fn parse(text: &str) -> State<'_> {
    let mut lines = text.lines();
    State {
        playing: lines.next() == Some("1"),
        title: lines.next().unwrap_or_default(),
        artist: lines.next().unwrap_or_default(),
        art: lines.next().and_then(|s| s.parse().ok()).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_is_always_consumed_before_presentation_fields() {
        for status in ["0", "1"] {
            let text = format!("{status}\nSong\nArtist\n42\n");
            let state = parse(&text);
            assert_eq!(state, State {
                playing: status == "1", title: "Song", artist: "Artist", art: 42,
            });
            for play in [false, true] {
                for paused in [false, true] {
                    assert_eq!(play && !paused && state.playing, play && !paused && status == "1");
                    assert_eq!((state.title, state.artist, state.art), ("Song", "Artist", 42));
                }
            }
        }
    }

    #[test]
    fn empty_stop_and_incomplete_states_keep_fields_in_place() {
        assert_eq!(parse("0\n\n\n0\n"), State { playing: false, title: "", artist: "", art: 0 });
        assert_eq!(parse("1\nSong\n\n9\n"), State { playing: true, title: "Song", artist: "", art: 9 });
        assert_eq!(parse(""), State { playing: false, title: "", artist: "", art: 0 });
        assert_eq!(parse("0\nSong\nArtist\ninvalid\n").art, 0);
    }
}
