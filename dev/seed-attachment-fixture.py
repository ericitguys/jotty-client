import json, urllib.request, zlib, struct, os, uuid

BASE = 'http://127.0.0.1:1122'
KEY = json.load(open('/coding/jotty/dev/data/users/users.json'))[0]['apiKey']

def get(path):
    return json.load(urllib.request.urlopen(
        urllib.request.Request(BASE + path, headers={'X-API-Key': KEY}), timeout=10))

health = json.load(urllib.request.urlopen(BASE + '/api/health', timeout=10))
print('health:', health)
lists = get('/api/checklists').get('checklists', [])
print('checklists:', [l['title'] for l in lists][:6])
notes = get('/api/notes').get('notes', [])
print('notes:', len(notes))

def chunk(t, d):
    c = struct.pack('>I', len(d)) + t + d
    return c + struct.pack('>I', zlib.crc32(t + d) & 0xffffffff)

png = (b'\x89PNG\r\n\x1a\n'
       + chunk(b'IHDR', struct.pack('>IIBBBBB', 1, 1, 8, 2, 0, 0, 0))
       + chunk(b'IDAT', zlib.compress(b'\x00\xff\x00\x00'))
       + chunk(b'IEND', b''))
item_uuid = str(uuid.uuid4())
name = 'fixture-red.png'
d = '/coding/jotty/dev/data/attachments/' + item_uuid
os.makedirs(d, exist_ok=True)
path = os.path.join(d, name)
open(path, 'wb').write(png)

note = ('# Attachment Fixture\n\n<!-- uuid: '
        + str(uuid.uuid4()) + ' -->\n\nA fixture image for CAPTUREPIP #21 P3:\n\n'
        + '![fixture-red](/api/attachment/' + item_uuid + '/' + name + ')\n')
body = json.dumps({'title': 'Attachment Fixture', 'content': note, 'category': 'INBOX'}).encode()
req = urllib.request.Request(BASE + '/api/notes', data=body, method='POST',
                             headers={'X-API-Key': KEY, 'Content-Type': 'application/json'})
resp = json.load(urllib.request.urlopen(req, timeout=10))
print('note title:', resp.get('data', {}).get('title', resp))

# locateItem(uuid) greps the note tree for the URL uuid — re-key the folder to
# the CREATED note's uuid and re-embed the URL with it (source-verified 1.29.1:
# folderOf lowercases; fileOf requires isCleanName; mayView = owner via key).
notes = get('/api/notes').get('notes', [])
mine = [n for n in notes if n.get('title') == 'Attachment Fixture' and not n.get('deleted')]
note_id = mine[0]['id']
old_dir = d
new_dir = '/coding/jotty/dev/data/attachments/' + note_id.lower()
if note_id.lower() != item_uuid:
    os.rename(old_dir, new_dir)
url_path = '/api/attachment/' + note_id + '/' + name
content = ('# Attachment Fixture\n\nA fixture image for CAPTUREPIP #21 P3:\n\n'
           + '![fixture-red](%s)\n' % url_path)
put = json.dumps({'title': 'Attachment Fixture', 'content': content,
                  'originalCategory': 'INBOX'}).encode()
rep = urllib.request.Request(BASE + '/api/notes/' + note_id, data=put, method='PUT',
                             headers={'X-API-Key': KEY, 'Content-Type': 'application/json'})
urllib.request.urlopen(rep, timeout=10).read()

probe = urllib.request.Request(BASE + url_path, headers={'X-API-Key': KEY})
served = urllib.request.urlopen(probe, timeout=10).read()
print('note id:', note_id)
print('served bytes:', len(served), '/ disk:', len(png), '/ match:', served == png)
print('ATTACH_PATH=' + url_path)
print('NOTE_ID=' + note_id)

