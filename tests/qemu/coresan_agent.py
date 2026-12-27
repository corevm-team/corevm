"""Optional Linux agent proof for the private CoreSAN restart-target lab."""
import base64
import hashlib
import re
import tarfile

TEST = 'agent::open_guest::guest_coresan_verify'
MARKER = 'AGENT_VERIFY_OK slots=1'


def payload_hashes(archive):
    # Bind evidence to the exact bytes on the read-only payload drive.
    with tarfile.open(archive, 'r:') as tar:
        hashes = []
        for name in ('vmm-san', 'agent-tests'):
            member = tar.getmember(name)
            if not member.isfile() or not member.mode & 0o111:
                raise ValueError('Missing executable in CoreSAN payload')
            with tar.extractfile(member) as stream:
                hashes.append(hashlib.file_digest(stream, 'sha256').hexdigest())
    if hashes[0] == hashes[1]:
        raise ValueError('Expected distinct CoreSAN and agent executables')
    return tuple(hashes)


def check_binaries(guest, hashes):
    names = ['/lab/vmm-san']
    if guest.index == 1:
        names.append('/lab/agent-tests')
    raw = guest.run('sha256sum ' + ' '.join(names), 30)
    if raw.replace('\r', '').splitlines() != [f'{digest}  {name}' for digest, name in zip(hashes, names)]:
        raise RuntimeError('CoreSAN guest executable mismatch')


# Rust --nocapture prints the test prefix before println!("\nAGENT_VERIFY_OK ...").
# Accept exactly one standalone marker and the corresponding libtest success.
CHECK = r'''awk '
    /^$/ {next}
    {line[++n]=$0}
    END {if (!(n==5 && line[1]=="running 1 test" &&
          (line[2]=="test @TEST@ ... " || line[2]=="test @TEST@ ...") && line[3]=="@MARKER@" && line[4]=="ok" &&
          line[5] ~ /^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in [0-9]+\.[0-9]+s$/)) exit 1; print line[3]}
' agent.out'''.replace('@TEST@', TEST).replace('@MARKER@', MARKER).replace('\n', ' ')


def verify(guest, hashes, document):
    if guest.index != 1 or guest.name != 'node2' or not re.fullmatch(r'/var/tmp/coresan\.[a-zA-Z0-9]{8}', guest.root):
        raise RuntimeError('Wrong CoreSAN agent target')
    check_binaries(guest, hashes)
    digest = hashlib.sha256(document).hexdigest()
    encoded = base64.b64encode(document).decode('ascii')
    if len(encoded) > 3000:
        raise ValueError('CoreSAN agent input too large for serial transport')
    guest.run(f'umask 077; set -C; test -f header && test ! -L header && '
              f'printf %s {encoded} | base64 -d >verify.json && '
              f'printf "%s  verify.json\\n" {digest} | sha256sum -c --status')
    # Never relay the Rust output, panic text or header over the serial console.
    command = ('unset http_proxy https_proxy all_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY; '
               'timeout -k 2 30 /lab/ld-linux-x86-64.so.2 --library-path /lab /lab/agent-tests '
               f'--exact {TEST} --ignored --nocapture --test-threads=1 >agent.out 2>agent.err && '
               f'! grep -q AGENT_VERIFY agent.err && {CHECK}')
    if guest.run(command, 38) != MARKER:
        raise RuntimeError('Missing serial agent verification')
    return digest
