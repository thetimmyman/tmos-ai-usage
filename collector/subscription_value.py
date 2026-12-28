"""Observed-activity comparisons and explicit user subscription prices.

These are provisional utilization scores, never validated-task economics.
"""
import argparse
import fcntl
import json
import math
import os
import re
import tempfile
from datetime import datetime, timezone, timedelta
from pathlib import Path

PROVIDERS = ('claude-code', 'codex', 'clinepass', 'command-code', 'opencode-go', 'antigravity')
# Dated published estimates, not billed amounts. Exact plan matching only.
REFERENCES = {
    ('claude-code', 'default_claude_max_20x'): (200, 'https://support.claude.com/en/articles/11049741-what-is-the-max-plan'),
    ('claude-code', 'default_claude_max_5x'): (100, 'https://support.claude.com/en/articles/11049741-what-is-the-max-plan'),
    ('command-code', 'GOAT'): (10, 'https://commandcode.ai/docs/resources/pricing-limits'),
    ('opencode-go', 'OpenCode Go'): (10, 'https://opencode.ai/go'),
}
REFERENCE_OBSERVED = '2026-09-24T18:20:00Z'


def amount(value):
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise ValueError('price must be a finite nonnegative USD amount')
    return value


def atomic_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temp = tempfile.mkstemp(prefix='.subscription-', dir=path.parent)
    try:
        with os.fdopen(fd, 'w') as stream:
            json.dump(value, stream, allow_nan=False)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temp, path)
    finally:
        if os.path.exists(temp): os.unlink(temp)


def save_price(directory, provider, price, cycle, *, source_kind='user', source_sha256=None):
    if cycle not in ('month', 'year'):
        raise ValueError('unsupported billing cycle')
    if provider not in PROVIDERS:
        from usage_collector import load_definitions, load_extra_accounts

        definitions, _ = load_definitions()
        if not any(spec['id'] == provider for spec in (*load_extra_accounts(), *definitions)):
            raise ValueError('unsupported provider')
    amount(price)
    if source_kind not in ('user', 'receipt'):
        raise ValueError('unsupported price source')
    if source_kind == 'receipt':
        if not isinstance(source_sha256, str) or not re.fullmatch(r'[0-9a-f]{64}', source_sha256):
            raise ValueError('receipt-derived price requires a SHA-256 source digest')
    elif source_sha256 is not None:
        raise ValueError('source digest is only valid for receipt-derived prices')
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    with os.fdopen(os.open(directory / 'subscriptions.lock', os.O_CREAT | os.O_RDWR, 0o600), 'w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = directory / 'subscriptions.json'
        data = json.loads(path.read_text()) if path.exists() else {}
        if not isinstance(data, dict): raise ValueError('invalid subscription settings')
        data[provider] = {'amount_usd': price, 'cycle': cycle, 'source_kind': source_kind,
                          'recorded_at': datetime.now(timezone.utc).isoformat()}
        if source_kind == 'receipt': data[provider]['source_sha256'] = source_sha256
        atomic_json(path, data)


def price_for(row, configured, now):
    provider = row['provider']
    if provider in configured:
        p = configured[provider]
        total = amount(p['amount_usd'])
        if p['cycle'] not in ('month', 'year'): raise ValueError('invalid cycle')
        source_kind = p.get('source_kind', 'user')
        if source_kind not in ('user', 'receipt'): raise ValueError('invalid price source')
        if source_kind == 'receipt' and (not isinstance(p.get('source_sha256'), str)
                or not re.fullmatch(r'[0-9a-f]{64}', p['source_sha256'])):
            raise ValueError('invalid receipt source digest')
        if source_kind == 'receipt':
            basis = 'last invoice amount — not guaranteed future charge'
            source = 'Local private invoice receipt'
        else:
            basis = 'user-entered subscription fee'
            source = 'Local subscription settings'
        return {'monthly_usd': total / (12 if p['cycle'] == 'year' else 1),
                'amount_usd': total, 'cycle': p['cycle'], 'basis': basis,
                'source': source, 'source_kind': source_kind, 'estimated': False,
                'recorded_at': p.get('recorded_at')}
    quote = row.get('subscription_quote')
    if provider == 'clinepass' and isinstance(quote, dict):
        total = amount(quote['amount_usd'])
        if quote['cycle'] not in ('month', 'year'): raise ValueError('invalid quote cycle')
        return {'monthly_usd': total / (12 if quote['cycle'] == 'year' else 1),
                'amount_usd': total, 'cycle': quote['cycle'], 'basis': 'provider plan quote — confirm actual fee',
                'source': 'Cline plan API (USD cents per seat)', 'estimated': True}
    ref = REFERENCES.get((provider, row.get('plan_tier') or row.get('plan')))
    observed = datetime.fromisoformat(REFERENCE_OBSERVED.replace('Z', '+00:00'))
    if ref and timedelta(0) <= now - observed <= timedelta(days=30):
        return {'monthly_usd': ref[0], 'amount_usd': ref[0], 'cycle': 'month',
                'basis': 'published price estimate — confirm actual fee', 'estimated': True,
                'source': ref[1], 'observed_at': REFERENCE_OBSERVED}
    return None


def attach(document, directory, now=None):
    now = now or datetime.now(timezone.utc)
    try:
        configured = json.loads((Path(directory) / 'subscriptions.json').read_text())
        if not isinstance(configured, dict): configured = {}
    except (OSError, ValueError): configured = {}
    import pi_activity
    try: pi = pi_activity.scan(now=now)
    except OSError: pi = {}
    # Pi's sessions under a relative directory are not read (`pi_activity.sessions_location`).
    unfollowed = pi_activity.sessions_location()[1]
    # Activity is the useful default while the validated evidence channel is empty.
    document['comparison_mode'] = 'validated' if document['providers'] and all(r.get('economics') for r in document['providers']) else 'activity'
    for row in document['providers']:
        try: price = price_for(row, configured, now)
        except (TypeError, ValueError, KeyError): price = None
        stats = row.get('stats') or {}
        total = stats.get('totals') or {}
        turns = total.get('prompts') if stats.get('available') is True else None
        if type(turns) is not int or turns < 0: turns = None
        pi_counts = pi.get(row['provider'], {})
        scan = stats.get('scan') if isinstance(stats.get('scan'), dict) else {}
        # The collector merges Pi sessions into some providers' own history and records how many
        # prompts came from them (`scan.pi_prompts`). Those Pi turns are counted already.
        merged = stats.get('available') is True and type(scan.get('pi_prompts')) is int and scan['pi_prompts'] >= 0
        if merged:
            pi_turns = scan['pi_prompts']
            cli_turns = max(0, turns - pi_turns) if turns is not None else None
            sessions = total.get('sessions') or 0
            source = str(stats.get('source') or '')
        else:
            pi_turns = pi_counts.get('turns', 0)
            if pi_counts.get('turns'):
                turns = (turns or 0) + pi_counts['turns']
            cli_turns = total.get('prompts') if stats.get('available') else None
            sessions = (total.get('sessions') or 0) + pi_counts.get('sessions', 0) if stats.get('available') or pi_counts else None
            source = str(stats.get('source') or '') + (' + ' + pi_activity.display(pi_activity.sessions_dir()) if pi_counts.get('turns') else '')
        reason = ('Set your subscription price in this provider tab.' if price is None else
                  'No observed local turns available.' if turns is None else
                  'Provisional: observed local turns / monthly subscription fee; incomplete harness coverage. Not task quality or cost per completed task.')
        if unfollowed is not None and row['provider'] in set(pi_activity.ALIASES.values()):
            reason += ' ' + pi_activity.unfollowed_note(unfollowed)
        coverage_days = stats.get('coverage_days')
        if coverage_days is None and pi_counts:
            coverage_days = 30
        row['activity'] = {'observed_turns': turns,
                           'pi_turns': pi_turns,
                           'cli_turns': cli_turns, 'observed_sessions': sessions,
                           'window_days': coverage_days or None, 'price': price,
                           'source': source,
                           'first_date': total.get('first_date'), 'last_date': total.get('last_date'),
                           'reason': reason}
        row['economics_reason'] = ('Validated outcome and recognized-spend receipts connected.' if row.get('economics') else
                                   'Validated task outcomes and matched recognized spend are not connected. Request success does not establish task validation.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--state-dir', type=Path, required=True)
    parser.add_argument('--provider', required=True)
    parser.add_argument('--amount', type=float, required=True)
    parser.add_argument('--cycle', choices=('month', 'year'), required=True)
    parser.add_argument('--source-kind', choices=('user', 'receipt'), default='user')
    parser.add_argument('--source-sha256', help='required only for receipt-derived prices')
    args = parser.parse_args()
    try: save_price(args.state_dir, args.provider, args.amount, args.cycle,
                    source_kind=args.source_kind, source_sha256=args.source_sha256)
    except (OSError, ValueError, TypeError) as error: parser.exit(2, str(error) + '\n')
