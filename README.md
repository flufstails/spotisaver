# spotisaver

CLI downloader for [spotisaver.net](https://spotisaver.net/en1) written in Rust.

Grabs tracks, albums, and playlists by pulling session cookies and request-signing keys from the page, then downloading MP3s concurrently (or using the server-side ZIP flow with `--zip`).

## Build

```sh
cargo build --release
```

Binary lands at `target/release/spotisaver.exe` (or `target/release/spotisaver` on Linux/macOS).

## Usage

Download a track:

```sh
spotisaver "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT"
```

List tracks without downloading:

```sh
spotisaver --list "https://open.spotify.com/album/..."
```

Pick specific tracks from a playlist:

```sh
spotisaver -o ./music -t "1,3-5" -c 4 "https://open.spotify.com/playlist/..."
```

Request a server-side ZIP instead of individual MP3s:

```sh
spotisaver --zip "https://open.spotify.com/playlist/..."
```

## License

MIT - [flufstails](https://github.com/flufstails)
