import json
import tempfile
import unittest
from datetime import datetime,timezone
from pathlib import Path
import pi_activity

class PiActivityTest(unittest.TestCase):
    def test_attribution_dedupe_and_unknown_provider(self):
        with tempfile.TemporaryDirectory() as d:
            rows=[{'type':'session','id':'one'}]
            def msg(id,role,provider=None):return {'id':id,'type':'message','timestamp':'2026-09-24T12:00:00Z','message':{'role':role,'provider':provider,'content':'SECRET never projected'}}
            rows += [msg('u','user'),msg('a','assistant','commandcode'),msg('b','assistant','commandcode'),msg('v','user'),msg('c','assistant','openrouter')]
            text=''.join(json.dumps(r)+'\n' for r in rows)
            Path(d,'one.jsonl').write_text(text);Path(d,'copy.jsonl').write_text(text)
            out=pi_activity.scan(d,datetime(2026,9,24,13,tzinfo=timezone.utc))
            self.assertEqual(out,{'command-code':{'turns':1,'sessions':1}})
            self.assertNotIn('SECRET',json.dumps(out))

    def test_google_ai_ultra_attribution_and_dedupe(self):
        with tempfile.TemporaryDirectory() as d:
            def msg(id, role, provider=None):
                return {'id': id, 'type': 'message', 'timestamp': '2026-09-24T12:00:00Z',
                        'message': {'role': role, 'provider': provider, 'content': 'SECRET never projected'}}
            parent_rows = [
                {'type': 'session', 'id': 'ultra-1'},
                msg('u1', 'user'), msg('a1', 'assistant', 'google-ai-ultra'), msg('a2', 'assistant', 'google-ai-ultra'),
                msg('u2', 'user'), msg('a3', 'assistant', 'google-ai-ultra'),
                msg('u3', 'user'), msg('a4', 'assistant', 'google'),
            ]
            parent_text = ''.join(json.dumps(r) + '\n' for r in parent_rows)
            parent_path = Path(d, 'ultra-1.jsonl')
            parent_path.write_text(parent_text)
            Path(d, 'ultra-1-copy.jsonl').write_text(parent_text)
            fork_rows = [
                {'type': 'session', 'id': 'ultra-fork', 'parentSession': str(parent_path)},
                msg('u1', 'user'), msg('a1', 'assistant', 'google-ai-ultra'),
                msg('u4', 'user'), msg('a5', 'assistant', 'google-ai-ultra'),
            ]
            Path(d, 'ultra-fork.jsonl').write_text(''.join(json.dumps(r) + '\n' for r in fork_rows))
            out = pi_activity.scan(d, datetime(2026, 9, 24, 13, tzinfo=timezone.utc))
            self.assertEqual(out, {'antigravity': {'turns': 3, 'sessions': 2}})
            self.assertNotIn('SECRET', json.dumps(out))

    def test_damaged_utf8_does_not_abort_collection(self):
        with tempfile.TemporaryDirectory() as d:
            Path(d, 'damaged.jsonl').write_bytes(b'\xff\xfe\n')
            self.assertEqual(pi_activity.scan(d), {})
