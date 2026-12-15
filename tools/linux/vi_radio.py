#!/usr/bin/python3
"""Run the Linux game launcher alongside a Spotify-only MPRIS controller."""
import os
import json
import mmap
import struct
import threading
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
from gi.repository import Gio, GLib

PLAYER = 'org.mpris.MediaPlayer2.Player'
PROPS = 'org.freedesktop.DBus.Properties'


def pactl(*args):
    return subprocess.check_output(['pactl', *map(str,args)], text=True, timeout=2).strip()


class CarAudio:
    def __init__(self, folder):
        with (folder/'audio').open('w+b') as f:
            f.truncate(4+32*3840)
            self.ring = mmap.mmap(f.fileno(), 0)
        self.name = f'larp_spotify_{os.getpid()}'
        self.module = self.reader = self.thread = None
        self.routes = {}
        self.seq = self.check = self.last = 0
        self.failed = False

    @staticmethod
    def streams():
        return {s['index']:s['sink'] for s in json.loads(pactl('-f','json','list','sink-inputs'))
                if s['properties'].get('application.process.binary','').lower() == 'spotify'
                or s['properties'].get('application.name','').lower() == 'spotify'}

    def pump(self):
        with self.reader.stdout as pipe:
            while len(block := pipe.read(3840)) == 3840:
                pos = 4 + (self.seq % 32)*3840
                self.ring[pos:pos+3840] = block
                self.seq = (self.seq+1) & 0xffffffff
                struct.pack_into('<I', self.ring, 0, self.seq)
                self.last = time.monotonic()

    def update(self, wanted):
        if not wanted:
            self.close()
            self.failed = False
            return False
        if self.failed:
            return False
        now = time.monotonic()
        if now < self.check:
            return bool(self.routes)
        self.check = now + .8
        try:
            streams = self.streams()
            if not streams:
                self.close()
                return False
            if not self.module:
                self.module = pactl('load-module','module-null-sink','sink_name='+self.name,
                    'rate=48000','channels=2',
                    'sink_properties=device.description=LarpSpotify')
                sinks = json.loads(pactl('-f','json','list','sinks'))
                self.index = next(s['index'] for s in sinks if s['name']==self.name)
                if pactl('get-default-sink') == self.name:
                    raise RuntimeError('virtual output became default')
                self.reader = subprocess.Popen(['parec','--raw','--format=s16le','--channels=2',
                    '--rate=48000','--latency-msec=40','--device='+self.name+'.monitor',
                    '--property=object.linger=false','--property=node.dont-reconnect=true'],
                    stdout=subprocess.PIPE)
                self.last = time.monotonic()
                self.thread = threading.Thread(target=self.pump, daemon=True)
                self.thread.start()
            if self.reader.poll() is not None or time.monotonic()-self.last > 1.5:
                raise RuntimeError('monitor unavailable')
            for index, sink in streams.items():
                if sink != self.index:
                    if index in self.routes:
                        raise RuntimeError('output changed manually')
                    pactl('move-sink-input',index,self.index)
                    self.routes[index] = sink
                    print('VI Radio: Spotify → PipeWire → GTA',flush=True)
            return bool(self.routes)
        except (OSError, subprocess.SubprocessError, RuntimeError, StopIteration, ValueError) as exc:
            print('Spotify: falling back to desktop output:',exc,file=sys.stderr)
            self.close()
            self.failed = True
            return False

    def close(self):
        if not self.module:
            return
        if self.reader:
            self.reader.terminate()
            try:
                self.reader.wait(timeout=1)
            except subprocess.TimeoutExpired:
                self.reader.kill()
                self.reader.wait()
            self.thread.join(timeout=1)
        try:
            streams = self.streams()
            for index, sink in self.routes.items():
                if streams.get(index) == self.index:
                    pactl('move-sink-input',index,sink)
        except (OSError, subprocess.SubprocessError, ValueError) as exc:
            print('Spotify: restoring default output:',exc,file=sys.stderr)
        finally:
            pactl('unload-module',self.module)
            self.routes.clear()
            self.module = self.reader = self.thread = None
            self.check = 0


class Radio:
    def __init__(self, folder):
        self.folder = folder
        self.audio = CarAudio(folder)
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.commands = (0, 0)
        self.requested = None
        self.retry_at = 0

    def call(self, method, args=None, interface=PLAYER):
        return self.bus.call_sync('org.mpris.MediaPlayer2.spotify',
            '/org/mpris/MediaPlayer2', interface, method, args, None,
            Gio.DBusCallFlags.NO_AUTO_START, 800, None).unpack()

    def stop(self):
        try:
            if self.requested:
                self.call('Pause')
        except GLib.Error:
            pass
        self.requested = None
        self.audio.close()

    def tick(self):
        path = self.folder/'request'
        try:
            if time.time()-path.stat().st_mtime > 3:
                return self.stop()
            play, feed, nxt, prev = map(int, path.read_text().split())
        except FileNotFoundError:
            return self.stop()
        try:
            props = self.call('GetAll',GLib.Variant('(s)',(PLAYER,)),PROPS)[0]
        except GLib.Error:
            self.audio.close()
            self.requested = None
            return
        playing = props.get('PlaybackStatus') == 'Playing'
        if play:
            self.audio.update(bool(feed))
            if not playing and time.monotonic() >= self.retry_at:
                self.call('Play')
                self.retry_at = time.monotonic()+1
            for old,new,method in zip(self.commands,(nxt,prev),('Next','Previous')):
                for _ in range(min(5,new-old)):
                    self.call(method)
        else:
            if self.requested is not False and playing:
                self.call('Pause')
            self.audio.update(False)
            self.retry_at = 0
        self.requested = bool(play)
        self.commands = (nxt,prev)
        meta = props.get('Metadata',{})
        lines = [str(int(playing)),meta.get('xesam:title',''),', '.join(meta.get('xesam:artist',[]))]
        tmp = self.folder/'state.tmp'
        tmp.write_text(''.join(' '.join(v.splitlines())+'\n' for v in lines),encoding='utf-8')
        tmp.replace(self.folder/'state')


def main():
    if len(sys.argv) < 2:
        sys.exit("Usage: vi_radio.py /path/to/launcher [args...]")
    base = Path(os.environ.get('LARP_LINUX_DATA', Path.home()/'.local/share/larp'))
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='vi-radio-',dir=base.resolve()) as folder:
        radio = Radio(Path(folder))
        env = dict(os.environ, LARP_SPOTIFY_BRIDGE='Z:'+folder.replace('/', '\\'))
        child = subprocess.Popen(sys.argv[1:],env=env)
        signal.signal(signal.SIGTERM,lambda *_:child.terminate())
        try:
            while child.poll() is None:
                try:
                    radio.tick()
                except (GLib.Error,OSError,ValueError,subprocess.SubprocessError) as exc:
                    print('VI Radio:',exc,file=sys.stderr)
                time.sleep(.15)
            return child.returncode
        finally:
            radio.stop()


if __name__ == '__main__':
    sys.exit(main())
