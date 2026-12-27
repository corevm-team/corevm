"""Read newc records in memory without executing guest PID 1."""
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch

import pci_smp_initramfs as builder


class Initramfs(unittest.TestCase):
    def test_exact_records(self):
        for size in range(4, 8):
            init = b'\x7fELF' + bytes(size - 4)
            archive = builder.newc(init)
            offset = 0
            entries = [(b'dev', 0o40755, 0, 0, b''),
                       (b'dev/console', 0o20600, 5, 1, b''),
                       (b'init', 0o100755, 0, 0, init),
                       (b'TRAILER!!!', 0, 0, 0, b'')]
            for ino, (name, mode, major, minor, payload) in enumerate(entries, 1):
                magic, *fields = struct.unpack_from('6s' + '8s'*13, archive, offset)
                self.assertEqual(magic, b'070701')
                self.assertEqual([int(f, 16) for f in fields],
                                 [ino, mode, 0, 0, 1, 0, len(payload), 0, 0, major, minor, len(name)+1, 0])
                offset += 110
                for part in (name+b'\0', payload):
                    end = offset + len(part)
                    self.assertEqual(archive[offset:end], part)
                    offset = (end + 3) & ~3
                    self.assertEqual(archive[end:offset], bytes(offset-end))
            self.assertEqual(offset, len(archive))

    def test_isolated_publication_and_cleanup(self):
        def compile_fixture(command, *, check, cwd, env):
            self.assertTrue(check)
            self.assertIn('-static', command)
            self.assertEqual(command[-1], str(builder.SOURCE))
            self.assertEqual(Path(env['TMPDIR']), cwd)
            (cwd/'init').write_bytes(b'fixture')

        with tempfile.TemporaryDirectory() as tmp, patch.object(builder.subprocess, 'run', compile_fixture):
            root = Path(tmp)
            out = root/'smp.cpio'
            builder.build(out)
            self.assertEqual(out.read_bytes(), builder.newc(b'fixture'))
            out.write_bytes(b'preserve')
            with self.assertRaises(FileExistsError):
                builder.build(out)
            self.assertEqual(out.read_bytes(), b'preserve')
            self.assertEqual(list(root.iterdir()), [out])
