"""Real Anki desktop (aqt, offscreen) with the pinned AnkiConnect add-on, for mata-fuzz.

Usage: python -I anki_desktop.py BASE_DIR ADDON_SRC [ORIGIN ...]

BASE_DIR must not exist yet; it becomes a disposable Anki base folder with one profile.
The add-on is copied into addons21/ and loaded by Anki's own add-on manager, exactly as
for a user. It binds port 0; once listening this prints `READY <port>` on stdout, then
serves until stdin closes (the parent's handle on our lifetime).
"""
import json
import os
import shutil
import sys
import threading
import uuid
from pathlib import Path

base = Path(sys.argv[1])
addon_src = Path(sys.argv[2])
origins = sys.argv[3:]
# AnkiWeb's id: the folder name Yomitan users actually have.
ADDON_DIR = '2055492159'

# Anki's IPC key is per user; a fixed key would attach to the user's own Anki.
os.environ['ANKI_SINGLE_INSTANCE_KEY'] = 'mata-oracle-' + uuid.uuid4().hex
os.environ.setdefault('QT_QPA_PLATFORM', 'offscreen')
os.environ['ANKI_NOHIGHDPI'] = '1'
# Ubuntu 24.04 forbids the unprivileged user namespaces Chromium's sandbox needs, which
# crashes Qt WebEngine on Linux CI. The oracle only renders Anki's own local pages.
os.environ.setdefault('QTWEBENGINE_DISABLE_SANDBOX', '1')

base.mkdir(parents=True)
addon = base / 'addons21' / ADDON_DIR
shutil.copytree(addon_src / 'plugin', addon)
(addon / 'meta.json').write_text(json.dumps({
    'name': 'AnkiConnect',
    'disabled': False,
    'config': {
        'webBindAddress': '127.0.0.1',
        'webBindPort': 0,
        # Pre-granted so requestPermission never opens a modal dialog.
        'webCorsOriginList': ['http://localhost'] + origins,
        'ignoreOriginList': [],
    },
}))

import anki.lang
import aqt

anki.lang.set_lang('en')
from aqt.profiles import ProfileManager

pm = ProfileManager(base)
pm.setupMeta()
pm.profiles()
pm.load(pm.profiles()[0])
pm.meta['firstRun'] = False
pm.meta['defaultLang'] = 'en'
pm.set_update_check(False)
pm.set_check_for_addon_updates(False)
pm.profile['autoSync'] = False
pm.profile['numBackups'] = 0
pm.save()
pm.db.close()

from aqt.qt import QTimer

app = aqt._run(['anki', '-b', str(base), '-p', pm.name or 'User 1', '-l', 'en'], exec=False)


def announce():
    module = sys.modules.get(ADDON_DIR)
    sock = getattr(getattr(getattr(module, 'ac', None), 'server', None), 'sock', None)
    if sock is None or aqt.mw is None or aqt.mw.col is None:
        QTimer.singleShot(50, announce)
        return
    print('READY {}'.format(sock.getsockname()[1]), flush=True)


def watch_parent():
    sys.stdin.read()
    # Skip Qt teardown: the profile is disposable and teardown can hang offscreen.
    os._exit(0)


threading.Thread(target=watch_parent, daemon=True).start()
QTimer.singleShot(0, announce)
app.exec()
