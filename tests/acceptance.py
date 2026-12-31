"""Acceptance against a running host on Windows: commands, the lease and who is let in.

    python tests/acceptance.py 'https://<token>@<IPv4>:8767/<certificate SHA-256>'

The host must be idle and human-owned. Assertions need Python without -O. Nothing runs on import.
"""
from __future__ import annotations

import argparse
import base64
import json
import threading
import time

from client import Client, HostError, Lease, expect_error


def check_run(client: Client) -> list[str]:
    """exec.run: one PowerShell command, waited for. `client` holds the lease."""
    run = client.run
    passed = []
    done = run('$name = "長頸鹿 \'a\' ""b"""\n"hello $name"\n(Get-Location).Path')
    assert done['state'] == 'succeeded' and done['exitCode'] == 0 and not done['outputTruncated'], done
    assert 'hello 長頸鹿 \'a\' "b"' in done['output'] and '\\Users\\' in done['output'], done
    passed.append('Several lines, quotes and non-ASCII text run as written, from the profile directory')
    assert run('cmd /c exit 7')['exitCode'] == 7
    assert run("cmd /c exit 7; 'fine'")['exitCode'] == 0
    assert run("Get-Process no-such-process -ErrorAction SilentlyContinue; 'fine'")['state'] == 'succeeded'
    thrown = run("'first'; throw 'stop here'; 'ne' + 'ver'")
    assert thrown['exitCode'] == 1 and 'first' in thrown['output'] and 'never' not in thrown['output'], thrown
    failed = run('Get-Item C:\\no-such-file-here')
    assert failed['state'] == 'failed' and failed['exitCode'] == 1 and 'no-such-file-here' in failed['output'], failed
    passed.append("A program's exit code is returned, and a failed last statement exits 1 with its error")
    started = time.monotonic()
    stopped = run("'before'; Start-Sleep -Seconds 60; 'after'", 3000)
    assert stopped['state'] == 'timed_out' and time.monotonic() - started < 20, stopped
    assert 'before' in stopped['output'] and 'after' not in stopped['output'], stopped
    assert client.call('windows_describe')['desktopBusy'] is False
    passed.append('A command is stopped at its deadline and what it printed is returned')
    long = run('1..20000 | ForEach-Object { "line $_" }', 60000)
    assert long['outputTruncated'] and len(long['output'].encode()) <= 64 * 1024, long['state']
    assert long['output'].rstrip().endswith('line 20000')
    passed.append('Long output keeps its end')
    def alive(pid: int) -> bool:
        seen = run(f'[bool](Get-Process -Id {pid} -ErrorAction SilentlyContinue); Stop-Process -Id {pid} -ErrorAction SilentlyContinue')
        return seen['output'].strip().splitlines()[0] == 'True'

    sleeper = "Start-Process powershell -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -WindowStyle Hidden -PassThru"
    for program in (sleeper, 'Start-Process charmap -PassThru'):
        started = time.monotonic()
        launched = run(f'({program}).Id')
        assert time.monotonic() - started < 20, launched
        assert alive(int(launched['output'].strip().splitlines()[-1])), launched
    passed.append('A program started with Start-Process outlives the command')
    late = run(f'({sleeper}).Id; Start-Sleep -Seconds 60', 5000)
    assert late['state'] == 'timed_out' and not alive(int(late['output'].strip().splitlines()[0])), late
    passed.append('A command stopped at its deadline takes what it started with it')
    expect_error(lambda: run(' '), 'invalid_arguments')
    expect_error(lambda: run('x' * 32001), 'invalid_arguments')
    passed.append('An empty or oversized command is refused before anything runs')
    return passed


def check_files(client: Client) -> list[str]:
    """file.read and file.write: a file moved in pieces. `client` holds the lease."""
    home = client.run('$env:USERPROFILE')['output'].strip()
    path = f'{home}\\windows-tools-acceptance\\長頸鹿.bin'
    data = bytes(range(256)) * 4096  # 1 MiB: two pieces each way
    piece = 512 * 1024
    began = time.monotonic()
    for start in range(0, len(data), piece):
        written = client.call('windows_file_write', {
            'path': path, 'data': base64.b64encode(data[start:start + piece]).decode(), 'append': start > 0})
    assert written['size'] == len(data), written
    back = b''
    while True:
        read = client.call('windows_file_read', {'path': path, 'offset': len(back)})
        back += base64.b64decode(read['data'])
        if len(back) >= read['size']:
            break
    seconds = time.monotonic() - began
    assert back == data
    expect_error(lambda: client.call('windows_file_read', {'path': 'relative.bin'}), 'invalid_arguments')
    expect_error(lambda: client.call('windows_file_read', {'path': path + '.gone'}), 'file_error')
    client.run(f"Remove-Item -Recurse -LiteralPath '{home}\\windows-tools-acceptance'")
    return [f'A file of {len(data)} bytes is written and read back in pieces, folders made ({seconds:.1f} s)']


def check_screen(client: Client) -> list[str]:
    """screen.windows and screen.elements: what the session's own system says of its screen."""
    seen = client.call('windows_screen_windows', {})
    assert seen['screen']['width'] > 0 and seen['screen']['height'] > 0, seen
    assert all(window['right'] > window['left'] and window['process'] for window in seen['windows']), seen
    read = client.call('windows_screen_elements', {})
    assert read['screen'] == seen['screen'] and read['cut'] is None, read
    return [f"The screen's {len(seen['windows'])} windows and the front one's "
            f"{len(read['elements'])} elements are read"]


def check_facts(client: Client) -> list[str]:
    """exec.parse, file.list, screen.at and screen.selection: what a step would touch, read before it runs."""
    passed = []

    def timed(tool: str, arguments: dict) -> tuple[dict, int]:
        began = time.monotonic()
        result = client.call(tool, arguments)
        return result, round((time.monotonic() - began) * 1000)

    marker = '$env:TEMP\\wt-acceptance-parsed.txt'
    told, took = timed('windows_exec_parse', {'command': 'del *.txt -Recurse > out.txt'})
    assert told == {
        'commands': [{'name': 'del', 'resolved': 'Remove-Item', 'kind': 'cmdlet', 'arguments': [
            {'parameter': None, 'text': '*.txt', 'constant': True},
            {'parameter': 'Recurse', 'text': None, 'constant': True}]}],
        'redirects': [{'to': 'out.txt', 'append': False, 'constant': True}], 'dynamic': [], 'errors': [],
        'reports': ['member_call', 'command_expression', 'invoke_expression', 'assignment_to_drive', 'type_definition',
                    'assignment', 'splat', 'expression_input', 'variable', 'other']}, told
    risky = client.call('windows_exec_parse', {'command': f"\"$('ran' | Set-Content {marker})\"; [IO.File]::Delete('x')"})
    assert [each['resolved'] for each in risky['commands']] == ['Set-Content'] and 'member_call' in risky['dynamic'], risky
    assert client.run(f'Test-Path {marker}')['output'].strip() == 'False'
    expect_error(lambda: client.call('windows_exec_parse', {'command': 'using module NoSuchModule'}), 'parse_error')
    for text, reason in [("foreach ($env:WT_ACCEPTANCE in 'set') { }", 'assignment_to_drive'),
                         ('Get-Item x | % Delete', 'member_call'), ('Get-Item $path', 'variable'),
                         ("'x' | Get-Item", 'expression_input'), ('$n = 1', 'assignment'), ('Get-Item @given', 'splat')]:
        found = client.call('windows_exec_parse', {'command': text})['dynamic']
        assert reason in found, (text, found)
    assert client.call('windows_exec_parse', {'command': 'Get-Item x | Select-Object Name'})['dynamic'] == []
    passed.append(f'A command is told of by its parser and not run ({took} ms)')

    home = client.run('$env:USERPROFILE')['output'].strip()
    folder = f'{home}\\windows-tools-acceptance'
    client.run(f"New-Item -ItemType Directory -Force '{folder}\\sub' | Out-Null; "
               f"'twelve bytes' | Set-Content -NoNewline '{folder}\\a.txt'; '' | Set-Content '{folder}\\sub\\b.txt'")
    listed, took = timed('windows_file_list', {'paths': ['*.txt', 'none.txt', 'sub'], 'from': folder, 'deep': True})
    assert [item['path'] for item in listed['items']] == [
        f'{folder}\\a.txt', f'{folder}\\sub', f'{folder}\\sub\\b.txt'], listed
    first = listed['items'][0]
    assert first['size'] == 12 and not first['folder'] and not first['link'], first
    assert 0 <= first['madeMsAgo'] < 60000 and 0 <= first['writtenMsAgo'] < 60000, first
    assert listed['missing'] == [f'{folder}\\none.txt'] and listed['told'] is True and listed['cut'] is None, listed
    expect_error(lambda: client.call('windows_file_list', {'paths': ['\\\\server.example.test\\share\\a.txt']}),
                 'invalid_arguments')
    # PowerShell reads this one as a.txt, whatever the pattern finds: the host does not guess.
    expect_error(lambda: client.call('windows_file_list', {'paths': ['none*\\..\\a.txt'], 'from': folder}),
                 'invalid_arguments')
    passed.append(f'The files paths name are listed with their ages, and another computer is not asked ({took} ms)')

    seen = client.call('windows_screen_windows', {})
    typed, took = timed('windows_screen_at', {})
    assert typed['screen'] == seen['screen'] and typed['cut'] in (None, 'unanswered'), typed
    # A key lands in the window in front, as the list of windows names it.
    assert (typed['lands'] or {}).get('id') == seen['front'], (typed, seen['front'])
    top = seen['windows'][0] if seen['windows'] else None
    if top:
        point = {'x': (top['left'] + top['right']) // 2, 'y': (top['top'] + top['bottom']) // 2}
        under, took = timed('windows_screen_at', point)
        # The middle of the window on top is in it, and its program tells of something there.
        assert under['lands'] and under['lands']['id'] == top['id'], (under, top)
        assert under['cut'] == 'unanswered' or (under['element'] and under['window']['id'] == top['id']), under
        assert isinstance(under['inside'], list), under
    expect_error(lambda: client.call('windows_screen_at', {'x': 1}), 'invalid_arguments')
    passed.append(f'The element at a point and the one with the keyboard are read ({took} ms)')

    # A File Explorer window on the folder, with one file selected in it as a click would.
    shell = ("$view = (New-Object -ComObject Shell.Application).Windows() | "
             f"Where-Object {{ $_.Document.Folder.Self.Path -eq '{folder}' }} | Select-Object -First 1; ")
    client.run(f"explorer.exe '{folder}'")
    chosen, took, until = None, 0, time.monotonic() + 30
    while time.monotonic() < until:
        client.run(shell + "if ($view) { $view.Document.SelectItem($view.Document.Folder.ParseName('a.txt'), 29) }")
        try:
            chosen, took = timed('windows_screen_selection', {})
        except HostError as error:  # no window is in front yet
            chosen = {'error': error.code, 'files': False, 'items': []}
        if chosen['files'] and chosen['items']:
            break
        time.sleep(1)
    client.run(shell + "if ($view) { $view.Quit() }; Start-Sleep -Milliseconds 500; "
               f"Remove-Item -Recurse -LiteralPath '{folder}'")
    # It has to be in front with the keyboard in its files: what was read last says what was there.
    assert chosen and chosen['files'] is True and chosen.get('cut') is None, chosen
    assert [item['path'].lower() for item in chosen['items']] == [f'{folder}\\a.txt'.lower()], chosen
    assert chosen['window']['process'].lower() == 'explorer.exe', chosen
    passed.append(f'The file selected in File Explorer is told with its path ({took} ms)')
    return passed


def check_lease(make) -> list[str]:
    """Who may run a command, and what ends one. `make()` gives a fresh client."""
    passed = []
    client = make()
    stranger = make()
    stranger.token = '0' * 64
    assert stranger.post('/mcp', {'jsonrpc': '2.0', 'id': 'x', 'method': 'tools/list', 'params': {}})[0] == 401
    assert sorted(tool['name'] for tool in client.tools()) == [
        'windows_describe', 'windows_exec_parse', 'windows_exec_run', 'windows_file_list', 'windows_file_read',
        'windows_file_write', 'windows_screen_at', 'windows_screen_elements', 'windows_screen_selection',
        'windows_screen_windows']
    passed.append('A wrong token is refused, and the tool list is the host\'s own tools')

    assert client.describe()['controlOwner'] == 'human'
    expect_error(lambda: client.run("'no lease'"), 'human_control')
    passed.append('Without the lease nothing runs')

    with Lease(client) as held:
        time.sleep(7)  # longer than the lease: only heartbeats keep it
        assert held.run("'still held'")['output'].strip() == 'still held'
        other = make()
        other.describe()
        assert other.control('control.resume')['target'] == held.target
        passed.append('Heartbeats keep the lease, and a second connector joins it instead of taking it')

        result = {}
        long = make()
        long.target = held.target
        thread = threading.Thread(target=lambda: result.update(
            long.run("'started'; Start-Sleep -Seconds 60; 'finished'", 90000)))
        thread.start()
        time.sleep(4)
        taker = make()
        taker.target = held.target
        assert taker.control('control.takeover')['controlOwner'] == 'human'
        thread.join(20)
        assert result.get('state') == 'cancelled' and 'finished' not in result['output'], result
        expect_error(lambda: held.run("'after takeover'"), 'stale_session')
    passed.append('A takeover stops the running command and ends the lease')

    client.describe()
    client.control('control.resume')
    time.sleep(7)  # no heartbeats
    expect_error(lambda: client.run("'expired'"), 'stale_session')
    assert client.describe()['lastRevocation']['reason'] == 'expired'
    passed.append('A lease without heartbeats ends by itself')

    with Lease(client) as held:
        marker = '$env:TEMP\\wt-acceptance-marker.txt'
        impatient = make()
        impatient.target = held.target
        try:
            impatient.call('windows_exec_run', {'command': f"Remove-Item -ErrorAction SilentlyContinue {marker}; "
                                                f"Start-Sleep -Seconds 12; 'late' | Set-Content {marker}",
                                                'timeoutMs': 60000}, timeout=3)
            raise AssertionError('the caller should have stopped waiting')
        except HostError as error:
            assert error.code == 'transport_error', error
        until = time.monotonic() + 10
        while held.call('windows_describe')['desktopBusy'] and time.monotonic() < until:
            time.sleep(0.5)
        time.sleep(12)
        assert held.run(f'Test-Path {marker}')['output'].strip() == 'False'
    passed.append('A caller that stops waiting stops its command, and the lease stays')
    assert client.describe()['controlOwner'] == 'human' and client.describe()['desktopBusy'] is False
    return passed


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('line', help='the line --install printed: https://<token>@<IPv4>:8767/<certificate SHA-256>')
    args = parser.parse_args(argv)
    if not __debug__:
        parser.error('Acceptance assertions require Python without -O.')

    def make() -> Client:
        return Client.from_line(args.line)

    description = make().describe()
    if description.get('controlOwner') != 'human' or description.get('desktopBusy') is not False:
        parser.error('The host must be idle and human-owned before testing.')
    passed = check_lease(make)
    client = make()
    with Lease(client) as held:
        passed += check_run(held)
        passed += check_files(held)
        passed += check_screen(held)
        passed += check_facts(held)
    print(json.dumps(passed, ensure_ascii=False, indent=1))


if __name__ == '__main__':
    main()
