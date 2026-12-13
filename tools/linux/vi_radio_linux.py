#!/usr/bin/env python3
"""Linux Spotify companion for vi_radio running as a Windows ASI under Proton.

Needs playerctl and pactl/parecord (PipeWire's pipewire-pulse compatibility works).
The ASI polls localhost:47632; captured 48 kHz float stereo is sent to UDP 47633.
"""
import base64
import hashlib
import json
import shutil
import socket
import subprocess
import threading
import time
from io import BytesIO
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse
from urllib.request import Request, urlopen

HTTP = ("127.0.0.1", 47632)
AUDIO = ("127.0.0.1", 47633)
SINK = "vi_radio_sink"
LOCK = threading.Lock()
WANT = False
ROUTE_ACTIVE = False
OWNED = False
STOP = threading.Event()
ROUTES = {}
SINK_MODULE = None
DEFAULT_SINK = None
ART_LOCK = threading.Lock()
ART_URL = None
ART_KEY = ""
ART_B64 = ""
MAX_ART_BYTES = 8 * 1024 * 1024
RGBA_BYTES = 256 * 256 * 4
# Let the paused audio pipeline drain while Spotify is still routed to the silent capture sink.
AUDIO_DRAIN_SECONDS = 0.6


def command(*args, check=False):
    return subprocess.run(args, check=check, text=True, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, timeout=3).stdout.strip()


def setup_sink():
    global SINK_MODULE, DEFAULT_SINK
    DEFAULT_SINK = command("pactl", "get-default-sink")
    sinks = json.loads(command("pactl", "-f", "json", "list", "sinks"))
    if not any(s.get("name") == SINK for s in sinks):
        SINK_MODULE = command("pactl", "load-module", "module-null-sink", "sink_name=" + SINK,
                              "sink_properties=device.description=vi_radio_capture")
    print(f"vi_radio Linux helper: null sink {SINK}; default sink {DEFAULT_SINK}", flush=True)


def spotify_inputs():
    inputs = json.loads(command("pactl", "-f", "json", "list", "sink-inputs"))
    sinks = json.loads(command("pactl", "-f", "json", "list", "sinks"))
    names = {str(s.get("index")): s.get("name") for s in sinks}
    found = []
    for item in inputs:
        props = item.get("properties") or {}
        ident = (props.get("application.process.binary") or props.get("application.name") or "").lower()
        if "spotify" in ident:
            found.append((str(item["index"]), names.get(str(item.get("sink")), DEFAULT_SINK)))
    return found


def route_audio(want):
    for ident, current_sink in spotify_inputs():
        if want and current_sink != SINK:
            ROUTES.setdefault(ident, current_sink)
            command("pactl", "move-sink-input", ident, SINK)
        elif not want and current_sink == SINK:
            restore = ROUTES.pop(ident, DEFAULT_SINK)
            command("pactl", "move-sink-input", ident, restore)


def player_status():
    try:
        return command("playerctl", "--player=spotify", "status").lower()
    except (subprocess.SubprocessError, FileNotFoundError):
        return "stopped"


def metadata(field):
    try:
        return command("playerctl", "--player=spotify", "metadata", "--format", "{{" + field + "}}")
    except (subprocess.SubprocessError, FileNotFoundError):
        return ""


def metadata_key(key):
    try:
        return command("playerctl", "--player=spotify", "metadata", key)
    except (subprocess.SubprocessError, FileNotFoundError):
        return ""


def decode_cover(data):
    """Decode/crop a cover on Linux; the ASI receives fixed-size RGBA and needs no Wine image codecs."""
    try:
        from PIL import Image, ImageOps
        resampling = getattr(Image, "Resampling", Image).LANCZOS
        with Image.open(BytesIO(data)) as image:
            square = ImageOps.fit(image.convert("RGBA"), (256, 256), method=resampling, centering=(0.5, 0.5))
            pixels = bytearray(square.tobytes())
    except ImportError:
        ffmpeg = shutil.which("ffmpeg")
        if not ffmpeg:
            raise RuntimeError("cover decoding needs python3-pillow or ffmpeg installed on Linux")
        result = subprocess.run([ffmpeg, "-v", "error", "-i", "pipe:0", "-vf",
                                 "scale=256:256:force_original_aspect_ratio=increase,crop=256:256",
                                 "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"],
                                input=data, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=10)
        if result.returncode != 0:
            raise RuntimeError(result.stderr.decode(errors="replace").strip() or "ffmpeg could not decode cover")
        pixels = bytearray(result.stdout)
    if len(pixels) != RGBA_BYTES:
        raise ValueError(f"decoded cover has {len(pixels)} bytes, expected {RGBA_BYTES}")
    for i in range(3, len(pixels), 4):
        pixels[i] = 255
    return bytes(pixels)


def art_for(enabled, seen_key):
    global ART_URL, ART_KEY, ART_B64
    if not enabled:
        return "", ""
    # Query the MPRIS key directly; some playerctl builds don't expose colon-named keys in --format templates.
    url = metadata_key("mpris:artUrl")
    with ART_LOCK:
        if url != ART_URL:
            ART_URL = url
            ART_KEY = hashlib.sha256(url.encode()).hexdigest() if url else ""
            ART_B64 = ""
            if url:
                try:
                    scheme = urlparse(url).scheme.lower()
                    if scheme not in ("http", "https", "file"):
                        raise ValueError(f"unsupported artwork URL scheme: {scheme or '(none)'}")
                    request = Request(url, headers={"User-Agent": "vi_radio/0.3"})
                    with urlopen(request, timeout=2) as response:
                        data = response.read(MAX_ART_BYTES + 1)
                    if len(data) > MAX_ART_BYTES:
                        raise ValueError("cover image exceeds 8 MiB")
                    pixels = decode_cover(data)
                    ART_B64 = base64.b64encode(pixels).decode("ascii")
                    print(f"vi_radio Linux helper: fetched and decoded cover ({len(pixels)} RGBA bytes)", flush=True)
                except Exception as exc:
                    print(f"vi_radio Linux helper: cover fetch failed: {exc}", flush=True)
            else:
                print("vi_radio Linux helper: Spotify MPRIS has no mpris:artUrl for this track", flush=True)
        return ART_KEY, ART_B64 if ART_KEY != seen_key else ""


def capture_audio():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    proc = None
    try:
        while not STOP.is_set():
            with LOCK:
                want = ROUTE_ACTIVE
            if not want:
                if proc is not None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=1)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                    proc = None
                time.sleep(.05)
                continue
            if proc is None:
                try:
                    proc = subprocess.Popen(["parec", "--device=" + SINK + ".monitor", "--format=float32le",
                                             "--rate=48000", "--channels=2", "--raw"],
                                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    print("vi_radio Linux helper: capturing Spotify monitor", flush=True)
                except OSError as exc:
                    print(f"vi_radio Linux helper: cannot start parec: {exc}", flush=True)
                    time.sleep(2)
                    continue
            data = proc.stdout.read(480 * 8)
            if len(data) != 480 * 8:
                proc.poll()
                if proc.returncode is not None:
                    err = proc.stderr.read().decode(errors="replace").strip()
                    print(f"vi_radio Linux helper: parec stopped: {err}", flush=True)
                    proc = None
                    time.sleep(.5)
                continue
            try:
                sock.sendto(data, AUDIO)
            except OSError as exc:
                print(f"vi_radio Linux helper: UDP send failed: {exc}", flush=True)
    finally:
        if proc is not None:
            proc.terminate()
            proc.wait(timeout=2)
        sock.close()


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        global WANT, ROUTE_ACTIVE, OWNED
        query = parse_qs(urlparse(self.path).query)
        with LOCK:
            WANT = query.get("want", ["0"])[0] == "1"
            ROUTE_ACTIVE = query.get("route", ["0"])[0] == "1"
            want = WANT
            route = ROUTE_ACTIVE
        try:
            status = player_status()
            was_playing = status == "playing"
            drain_before_unroute = False
            if query.get("skip", [""])[0] in ("next", "previous") and want:
                command("playerctl", "--player=spotify", query["skip"][0])
            elif query.get("pause_initial", ["0"])[0] == "1" and status == "playing":
                command("playerctl", "--player=spotify", "pause")
            elif want:
                if status != "playing":
                    command("playerctl", "--player=spotify", "play")
                OWNED = True
            elif OWNED and status == "playing" and not route:
                if query.get("keep_playing", ["0"])[0] != "1":
                    command("playerctl", "--player=spotify", "pause")
                    drain_before_unroute = True
                OWNED = False
            elif OWNED and not route:
                OWNED = False
            if drain_before_unroute:
                time.sleep(AUDIO_DRAIN_SECONDS)
            route_audio(route)
            status = player_status()
            art_key, art_b64 = art_for(query.get("art", ["0"])[0] == "1", query.get("seen_art", [""])[0])
            body = json.dumps({"playing": status == "playing", "was_playing": was_playing, "title": metadata("title"),
                               "artist": metadata("artist"), "art_key": art_key, "art_b64": art_b64}).encode()
            self.send_response(200)
        except Exception as exc:
            body = json.dumps({"error": str(exc)}).encode()
            self.send_response(500)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


def main():
    for app in ("playerctl", "pactl", "parec"):
        if shutil.which(app) is None:
            raise SystemExit(f"Missing required command: {app}")
    setup_sink()
    threading.Thread(target=capture_audio, name="vi_radio capture", daemon=True).start()
    server = ThreadingHTTPServer(HTTP, Handler)
    print(f"vi_radio Linux helper listening at http://{HTTP[0]}:{HTTP[1]}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        STOP.set()
        with LOCK:
            global WANT, ROUTE_ACTIVE
            WANT = False
            ROUTE_ACTIVE = False
        try:
            route_audio(False)
        except Exception:
            pass
        server.server_close()
        if SINK_MODULE:
            try:
                command("pactl", "unload-module", SINK_MODULE)
            except Exception:
                pass


if __name__ == "__main__":
    main()
