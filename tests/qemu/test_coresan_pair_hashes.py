"""Only the extra offline pin check. Full run verification remains mandatory."""
import unittest

import iso_metrics


class PairHashes(unittest.TestCase):
    def setUp(self):
        self.agent, self.service = 'a'*64, 'b'*64
        result = dict(interrupt_link=False, schema='corevm.coresan.v1', scenario='restart_target_local_identity',
                      agent_sha256=self.agent, san_sha256=self.service)
        self.rows = [{}, dict(result), result]

    def test_exact_roles_and_independent_pins(self):
        iso_metrics.check_pair_hashes(self.rows, self.agent, self.service)
        for pins in [(self.service, self.agent), ('c'*64, self.service),
                     (self.agent, 'c'*64), (self.agent, self.agent)]:
            with self.subTest(pins=pins), self.assertRaises(ValueError):
                iso_metrics.check_pair_hashes(self.rows, *pins)

    def test_malformed_even_if_recorded(self):
        for invalid in ('', 'a'*63, 'a'*65, 'A'*64, 'z'*64, self.agent+'\n'):
            for row in self.rows[1:]:
                row['agent_sha256'] = invalid
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                iso_metrics.check_pair_hashes(self.rows, invalid, self.service)

    def test_missing_result_or_conflicting_event(self):
        for field in ('agent_sha256', 'san_sha256'):
            for row in self.rows:
                changed = dict(row)
                if row is self.rows[-1]:
                    del row[field]
                else:
                    row[field] = 'c'*64
                with self.assertRaises(ValueError):
                    iso_metrics.check_pair_hashes(self.rows, self.agent, self.service)
                row.clear()
                row.update(changed)

    def test_other_scenarios_cannot_satisfy_pair_pins(self):
        for scenario in ('restart_target_agent', 'baseline', 'iso'):
            self.rows[-1]['scenario'] = scenario
            with self.assertRaises(ValueError):
                iso_metrics.check_pair_hashes(self.rows, self.agent, self.service)
