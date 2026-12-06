"""Upstream Anki (pylib/rslib) as a reference process for mata-fuzz differential suites.

Usage: python -I anki_oracle.py WORK_DIR

Reads one JSON request per stdin line and answers one JSON line on stdout:
`{"ok": true, "result": ...}` or `{"ok": false, "error": "...", "kind": "..."}`.
`kind` is the upstream exception class, so callers can tell a rejected input
(InvalidInput, SearchError, ...) from an oracle bug (anything else).
Only one collection is open at a time; `open` replaces it with a fresh one.
"""
import base64
import json
import time
import os
import shutil
import sqlite3
import sys
import traceback
from pathlib import Path

from anki.collection import (
    Collection,
    ExportAnkiPackageOptions,
    ImportAnkiPackageOptions,
    ImportAnkiPackageRequest,
)
from anki.models import MODEL_CLOZE
from anki.scheduler.v3 import CardAnswer
from anki.sync import SyncAuth
from anki.sync_pb2 import SyncCollectionResponse

work = Path(sys.argv[1])
work.mkdir(parents=True, exist_ok=True)
state = {'col': None, 'serial': 0, 'auth': None, 'high': 0}


class NoSuchDeck(Exception):
    """add_note names a deck that does not exist (upstream would silently use Default)."""


def col() -> Collection:
    if state['col'] is None:
        raise RuntimeError('no collection open')
    return state['col']


def close():
    if state['col'] is not None:
        state['col'].close()
        state['col'] = None


def op_open(req):
    close()
    state['serial'] += 1
    state['auth'] = None
    folder = work / 'col{}'.format(state['serial'])
    shutil.rmtree(folder, ignore_errors=True)
    folder.mkdir()
    state['col'] = Collection(str(folder / 'collection.anki2'))
    return {'path': str(folder / 'collection.anki2'), 'media_dir': col().media.dir()}


def add_notetype(spec):
    mm = col().models
    m = mm.new(spec['name'])
    if spec.get('cloze'):
        m['type'] = MODEL_CLOZE
    for name in spec['fields']:
        mm.add_field(m, mm.new_field(name))
    for t in spec['templates']:
        tmpl = mm.new_template(t['name'])
        tmpl['qfmt'] = t['qfmt']
        tmpl['afmt'] = t['afmt']
        mm.add_template(m, tmpl)
    if 'css' in spec:
        m['css'] = spec['css']
    return mm.add_dict(m).id


def deck_id(name):
    did = col().decks.id_for_name(name)
    if did is None:
        raise NoSuchDeck('no deck ' + name)
    return did


NOTETYPE_OPS = ('rename_notetype', 'clone_notetype', 'delete_notetype', 'set_css',
                'add_template', 'update_template', 'remove_template', 'change_notetype')


def apply_one(op):
    kind = op['op']
    c = col()
    if kind == 'add_deck':
        return c.decks.id(op['name'], create=True)
    if kind == 'add_notetype':
        return add_notetype(op)
    if kind == 'add_note':
        note = c.new_note(c.models.by_name(op['notetype']))
        note.fields = list(op['fields'])
        note.tags = list(op['tags'])
        did = c.decks.id_for_name(op['deck'])
        if did is None:
            raise NoSuchDeck('no deck ' + op['deck'])
        c.add_note(note, did)
        return {'note': note.id, 'cards': list(note.card_ids())}
    if kind == 'update_note':
        note = c.get_note(op['note'])
        note.fields = list(op['fields'])
        c.update_note(note)
        return {'cards': [[card.id, card.ord] for card in note.cards()]}
    if kind == 'delete_notes':
        return c.remove_notes(op['notes']).count
    if kind == 'add_tags':
        return c.tags.bulk_add(op['notes'], ' '.join(op['tags'])).count
    if kind == 'remove_tags':
        return c.tags.bulk_remove(op['notes'], ' '.join(op['tags'])).count
    if kind == 'rename_tag':
        return c.tags.rename(op['old'], op['new']).count
    if kind == 'delete_tags':
        return c.tags.remove(' '.join(op['tags'])).count
    if kind == 'clear_unused_tags':
        return c.tags.clear_unused_tags().count
    if kind == 'remove_empty_cards':
        # aqt `EmptyCardsDialog._delete_cards`: keeping notes leaves an all-empty
        # note its first card.
        to_delete = []
        for note in c.get_empty_cards().notes:
            skip = 1 if op['keep_notes'] and note.will_delete_note else 0
            to_delete.extend(note.card_ids[skip:])
        c.remove_cards_and_orphaned_notes(to_delete)
        return len(to_delete)
    if kind == 'rename_deck':
        c.decks.rename(deck_id(op['deck']), op['name'])
        return None
    if kind == 'reparent_decks':
        parent = 0 if op['parent'] is None else deck_id(op['parent'])
        return c.decks.reparent([deck_id(d) for d in op['decks']], parent).count
    if kind == 'remove_decks':
        dids = [deck_id(d) for d in op['decks']]
        # Every deck before removal, native names, so the caller can name the graves.
        before = c.db.all('select id, name from decks')
        return {'removed': c.decks.remove(dids).count, 'decks': before}
    if kind == 'card_state':
        # Cards come as (note id, template ordinal); a deleted note, or an ordinal the
        # note has no card for, names nothing.
        cids = [cid for nid, ord in op['cards']
                for cid in c.db.list('select id from cards where nid = ? and ord = ?', nid, ord)]
        change = op['change']
        if change == 'suspend':
            return c.sched.suspend_cards(cids).count
        if change == 'bury':
            return c.sched.bury_cards(cids, manual=True).count
        if change == 'restore':
            c.sched.unsuspend_cards(cids)
            return None
        return c.set_user_flag_for_cards(op['flag'], cids).count
    if kind in NOTETYPE_OPS:
        mm = c.models
        m = mm.by_name(op['notetype'])
        if m is None:
            raise KeyError('no notetype ' + op['notetype'])
        if kind == 'rename_notetype':
            m['name'] = op['name']
            mm.update_dict(m)
        elif kind == 'clone_notetype':
            # aqt's Models dialog clones through `copy`, then names the copy.
            clone = mm.copy(m, add=False)
            clone['name'] = op['name']
            mm.add_dict(clone)
        elif kind == 'delete_notetype':
            mm.remove(m['id'])
            return {'deleted': m['id']}
        elif kind == 'set_css':
            m['css'] = op['css']
            mm.update_dict(m)
        elif kind == 'add_template':
            t = mm.new_template(op['name'])
            t['qfmt'], t['afmt'] = op['qfmt'], op['afmt']
            mm.add_template(m, t)
            mm.update_dict(m)
        elif kind == 'update_template':
            t = m['tmpls'][op['ord']]
            t['name'], t['qfmt'], t['afmt'] = op['name'], op['qfmt'], op['afmt']
            mm.update_dict(m)
        elif kind == 'remove_template':
            mm.remove_template(m, m['tmpls'][op['ord']])
            mm.update_dict(m)
        elif kind == 'change_notetype':
            new = mm.by_name(op['new'])
            if new is None:
                raise KeyError('no notetype ' + op['new'])
            # aqt's Change Notetype dialog: the default request, then the user's maps.
            req = mm.change_notetype_info(old_notetype_id=m['id'], new_notetype_id=new['id']).input
            req.note_ids.extend(op['notes'])
            for key, slots in (('fields', req.new_fields), ('templates', req.new_templates)):
                if op[key] is not None:
                    del slots[:]
                    slots.extend(op[key])
            mm.change_notetype_of_notes(req)
        # Every card, so the caller can name the ones a template op generated.
        return {'cards': c.db.all('select id, nid, ord from cards order by id')}
    if kind == 'put_media':
        return c.media.write_data(op['name'], base64.b64decode(op['data']))
    if kind == 'trash_media':
        c.media.trash_files([op['name']])
        return None
    raise ValueError('unknown apply op ' + kind)


def ids_in(value):
    if isinstance(value, int):
        yield value
    elif isinstance(value, dict):
        for v in value.values():
            yield from ids_in(v)
    elif isinstance(value, list):
        for v in value:
            yield from ids_in(v)


def wait_past_issued_ids():
    # Upstream's next id is max(now_ms, highest + 1): after a deletion in the same
    # millisecond it hands a deleted note's id to a new one. Waiting until the clock
    # passes every id issued so far keeps ids unique, as they are at human speed. Whole
    # milliseconds, as rslib truncates: 0.3 ms past the highest id is still that id.
    while time.time_ns() // 1_000_000 <= state['high']:
        time.sleep(0.001)


def op_apply(req):
    # Each op answers separately: a rejected op must not hide the ones after it.
    out = []
    for op in req['ops']:
        if op['op'] in ('add_deck', 'add_notetype', 'add_note', 'clone_notetype', 'add_template',
                        'update_template', 'remove_template', 'change_notetype'):
            wait_past_issued_ids()
        try:
            result = apply_one(op)
            state['high'] = max([state['high'], *(i for i in ids_in(result) if i > 10**12)])
            out.append({'ok': True, 'result': result})
        except Exception as error:
            out.append({'ok': False, 'error': str(error), 'kind': type(error).__name__})
    return out


def op_export_db(req):
    path = col().path
    close()
    shutil.copyfile(path, req['path'])
    state['col'] = Collection(path)
    return None


def op_default_deck_hidden(req):
    def contains_default(node):
        return node.deck_id == 1 or any(contains_default(child) for child in node.children)

    return not contains_default(col().decks.deck_tree())


def op_find(req):
    if req['op'] == 'find_notes':
        return list(col().find_notes(req['query']))
    return list(col().find_cards(req['query']))


def op_notes_info(req):
    # Every note with its field count and (card id, ordinal) pairs: what a seeded edit
    # needs to pick a target without guessing at notetypes.
    c = col()
    return [[nid, len(c.get_note(nid).fields),
             c.db.all('select id, ord from cards where nid = ? order by ord', nid)]
            for nid in c.find_notes('')]


def op_row_ids(req):
    return col().db.list(req['sql'])


def joined(nodes, front_side=None):
    # Partial render stops before `[sound:]` extraction, the stage a template renderer
    # (not the reviewer) produces. The rest mirrors `anki.template.apply_custom_filters`
    # with no add-on hooks: FrontSide is injected, unknown filters pass the text through.
    parts = []
    for node in nodes:
        if node.WhichOneof('value') == 'text':
            parts.append(node.text)
        elif node.replacement.field_name == 'FrontSide' and front_side is not None:
            parts.append(front_side)
        else:
            parts.append(node.replacement.current_text)
    return ''.join(parts)


def op_render(req):
    c = col()
    nt = c.models.by_name(req['notetype'])
    note = c.new_note(nt)
    for name, value in req['fields'].items():
        note[name] = value
    template = dict(nt['tmpls'][0 if nt['type'] == MODEL_CLOZE else req['ord']])
    # A custom template bypasses notetype validation, as the card layout editor does.
    for side in ('qfmt', 'afmt'):
        if side in req:
            template[side] = req[side]
    template['ord'] = req['ord']
    out = c._backend.render_uncommitted_card_legacy(
        note=note._to_backend_note(),
        card_ord=req['ord'],
        template=json.dumps(template).encode(),
        fill_empty=False,
        partial_render=True,
    )
    question = joined(out.question_nodes)
    return {'question': question, 'answer': joined(out.answer_nodes, question)}


def op_import_apkg(req):
    log = col().import_anki_package(ImportAnkiPackageRequest(
        package_path=req['path'],
        options=ImportAnkiPackageOptions(with_scheduling=True, with_deck_configs=True),
    )).log
    return {
        'new': len(log.new), 'updated': len(log.updated), 'duplicate': len(log.duplicate),
        'conflicting': len(log.conflicting), 'first_field_match': len(log.first_field_match),
        'missing_notetype': len(log.missing_notetype), 'empty_first_field': len(log.empty_first_field),
        'found_notes': log.found_notes,
    }


def op_export_apkg(req):
    return col().export_anki_package(
        out_path=req['path'],
        options=ExportAnkiPackageOptions(
            with_scheduling=True, with_deck_configs=True, with_media=True, legacy=req['legacy']),
        limit=None,
    )


def op_media(req):
    folder = Path(col().media.dir())
    return {p.name: base64.b64encode(p.read_bytes()).decode() for p in sorted(folder.iterdir()) if p.is_file()}


def op_media_tracked(req):
    """Names upstream's media DB holds a file for. A folder file missing here is one its
    media sync recorded as deleted but left on disk: `remove_files` returns at the first
    file of a batch that is already gone, skipping the rest (rslib media/files.rs)."""
    path = Path(col().path)
    db = path.with_name(path.stem + '.media.db2')
    conn = sqlite3.connect(f'{db.as_uri()}?mode=ro', uri=True)
    try:
        return sorted(name for (name,) in conn.execute('SELECT fname FROM media WHERE csum IS NOT NULL'))
    finally:
        conn.close()


def op_check_database(req):
    return list(col()._backend.check_database())


REQUIRED = {v: k for k, v in SyncCollectionResponse.ChangesRequired.items()}


def op_set_steps(req):
    # The default preset's (re)learning steps and FSRS switch, as Anki's deck options save them.
    c = col()
    conf = c.decks.get_config(1)
    conf['new']['delays'] = list(req['learn'])
    conf['lapse']['delays'] = list(req['relearn'])
    c.decks.update_config(conf)
    c.set_config('fsrs', bool(req['fsrs']))
    return None


def op_answer(req):
    # The v3 answer path the review screen takes: next states, then answer_card. Time and
    # fuzz come from the process (libfaketime, ANKI_TEST_MODE), as the suite sets them.
    c = col()
    card = c.get_card(req['card'])
    states = c._backend.get_scheduling_states(card.id)
    new_state = [states.again, states.hard, states.good, states.easy][req['rating']]
    # build_answer reads the review screen's timer; the suite supplies the time taken.
    c.sched.answer_card(CardAnswer(
        card_id=card.id,
        current_state=states.current,
        new_state=new_state,
        rating=req['rating'],
        answered_at_millis=int(time.time() * 1000),
        milliseconds_taken=req['ms'],
    ))
    return None


def op_card_rows(req):
    c = col()
    cards = c.db.all('select id, type, queue, due, ivl, factor, reps, lapses, left, odue, odid '
                     'from cards order by id')
    revlog = c.db.all('select id, cid, ease, ivl, lastIvl, factor, time, type '
                      'from revlog order by id')
    return {'today': c.sched.today, 'cards': cards, 'revlog': revlog}


def op_sync(req):
    c = col()
    if state['auth'] is None:
        state['auth'] = c.sync_login(req['user'], req['password'], req['endpoint'])
    out = c.sync_collection(state['auth'], sync_media=False)
    required = REQUIRED[out.required]
    if required in ('FULL_UPLOAD', 'FULL_DOWNLOAD', 'FULL_SYNC'):
        upload = {'FULL_UPLOAD': True, 'FULL_DOWNLOAD': False}.get(required, req.get('prefer_upload', False))
        c.close_for_full_sync()
        try:
            c.full_upload_or_download(auth=state['auth'], server_usn=out.server_media_usn, upload=upload)
        finally:
            # Mirrors aqt/sync.py: rslib reopens the backend before returning even on error,
            # so pylib must reattach `c.db` or every subsequent oracle call hits `None`.
            c.reopen(after_full_sync=True)
    if req.get('media'):
        c.sync_media(state['auth'])
        while c.media_sync_status().active:
            pass
    return required


OPS = {
    'open': op_open,
    'apply': op_apply,
    'export_db': op_export_db,
    'find_notes': op_find,
    'default_deck_hidden': op_default_deck_hidden,
    'find_cards': op_find,
    'notes_info': op_notes_info,
    'row_ids': op_row_ids,
    'render': op_render,
    'import_apkg': op_import_apkg,
    'export_apkg': op_export_apkg,
    'media': op_media,
    'media_tracked': op_media_tracked,
    'check_database': op_check_database,
    'sync': op_sync,
    'set_steps': op_set_steps,
    'answer': op_answer,
    'card_rows': op_card_rows,
}


def main():
    for line in sys.stdin:
        req = json.loads(line)
        try:
            reply = {'ok': True, 'result': OPS[req['op']](req)}
        except Exception as error:
            reply = {'ok': False, 'error': str(error), 'kind': type(error).__name__,
                     'trace': traceback.format_exc()}
        sys.stdout.write(json.dumps(reply) + '\n')
        sys.stdout.flush()
    close()


main()
