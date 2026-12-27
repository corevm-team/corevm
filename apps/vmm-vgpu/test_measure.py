"""Offline measurement checks. No sockets, worker or adapter required."""
import contextlib
import io
from pathlib import Path
import unittest
from unittest.mock import patch

import measure


class BudgetTests(unittest.TestCase):
    def plan(self, *args):
        return measure.parse_plan(["--adapter", "synthetic", *args])

    def test_defaults_and_independent_changes(self):
        gib = 1 << 30
        args, clients = self.plan()
        self.assertEqual((args.frames, args.pool_bytes), (100, 8 * gib))
        self.assertEqual(clients, [(11, 15, 2 * gib, "cap"), (23, 65, 6 * gib, "weighted")])
        for option, index, field, value in [
            ("--cap-percent", 0, 1, 35), ("--weighted-percent", 1, 1, 85),
            ("--cap-bytes", 0, 2, 16 << 20), ("--weighted-bytes", 1, 2, 32800),
        ]:
            with self.subTest(option=option):
                expected = [list(c) for c in clients]
                expected[index][field] = value
                self.assertEqual(self.plan(option, str(value))[1], list(map(tuple, expected)))

    def test_maximum_pool_and_minimum_payload(self):
        args, clients = self.plan("--pool-bytes", str(measure.MAX_BYTES),
                                  "--cap-percent", "1", "--weighted-percent", "99",
                                  "--cap-bytes", "32800",
                                  "--weighted-bytes", str(measure.MAX_BYTES - 32800))
        self.assertEqual(sum(c[2] for c in clients), args.pool_bytes)
        self.assertEqual(args.pool_bytes, (1 << 64) - 1)

    def test_invalid_input_never_starts_worker(self):
        too_big = str(1 << 64)
        cases = [["--frames", "0"], ["--pool-bytes", "-1"], ["--pool-bytes", "0"], ["--pool-bytes", too_big],
                 ["--cap-percent", "36"], ["--pool-bytes", str((8 << 30) - 1)],
                 ["--pool-bytes", str(measure.MAX_BYTES), "--cap-bytes", str(measure.MAX_BYTES)]]
        for mode in ("cap", "weighted"):
            cases += [[f"--{mode}-percent", n] for n in ("-1", "0", "101")]
            cases += [[f"--{mode}-bytes", n] for n in ("-1", "0", "32799", too_big)]
        with patch.object(measure.subprocess, "Popen") as start, patch.object(measure.socket, "socket") as sock:
            for case in cases:
                with self.subTest(case=case), contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as error:
                        measure.main(["--adapter", "synthetic", "--worker", __file__, *case])
                    self.assertEqual(error.exception.code, 2)
            start.assert_not_called()
            sock.assert_not_called()

    def test_exact_limits_and_measurement_contract(self):
        argv = ["--worker", __file__, "--adapter", "synthetic", "--frames", "1",
                "--cap-percent", "25", "--weighted-percent", "75",
                "--cap-bytes", "32800", "--weighted-bytes", "50000", "--pool-bytes", "82800"]

        def launch(command, stderr):
            self.assertEqual(command[:4], [str(Path(__file__).resolve()), "--worker", "synthetic", "82800"])
            self.assertEqual([a.rsplit(":", 1)[0] for a in command[4:]],
                             ["11:25:32800:cap", "23:75:50000:weighted"])
            stderr.write(f"vm=11 mode=Cap percent=25 limit_bytes=32800 gpu_ns={cap_ns}\n")
            stderr.write(f"vm=23 mode=Weighted percent={weight} limit_bytes={limit} gpu_ns=900\n")
            return process

        with patch.object(measure.socket, "socket"), patch.object(measure, "exchange", return_value=1000), \
                patch.object(measure.subprocess, "Popen", side_effect=launch) as start:
            process = start.return_value
            process.wait.return_value = 0
            cap_ns, weight, limit = 250, 75, 50000
            with contextlib.redirect_stdout(io.StringIO()) as out:
                measure.main(argv)
            self.assertIn("gpu_wall_percent=25.000 percent=25 limit_bytes=32800", out.getvalue())
            self.assertIn("gpu_wall_percent=90.000 percent=75 limit_bytes=50000", out.getvalue())
            for cap_ns, weight, limit in [(251, 75, 50000), (250, 74, 50000), (250, 75, 49999)]:
                with contextlib.redirect_stdout(io.StringIO()) as out, self.assertRaises(RuntimeError):
                    measure.main(argv)
                self.assertEqual(out.getvalue(), "")


if __name__ == "__main__":
    unittest.main()
