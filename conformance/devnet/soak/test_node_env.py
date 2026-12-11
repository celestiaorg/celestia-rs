"""Environment of the Rust nodes the soak starts."""

import unittest

import soak


class RustNodeEnvTests(unittest.TestCase):
    def test_default_logs_propagation_and_consensus_at_debug(self):
        # A stalled node (#986) must leave enough in node.log to tell a
        # propagation stall from a consensus one; everything else stays info.
        env = soak.rs_env({}, 4)
        self.assertEqual(env["RUST_LOG"], "info,propagation=debug,consensus=debug")

    def test_rust_log_from_the_caller_wins(self):
        env = soak.rs_env({"RUST_LOG": "warn"}, 4)
        self.assertEqual(env["RUST_LOG"], "warn")

    def test_per_node_overrides_apply_to_that_node_only(self):
        base = {"SOAK_ENV_N4": "RUST_LOG=trace;MALLOC_CONF=background_thread:true"}
        env = soak.rs_env(base, 4)
        self.assertEqual(env["RUST_LOG"], "trace")
        self.assertEqual(env["MALLOC_CONF"], "background_thread:true")
        self.assertEqual(soak.rs_env(base, 3)["RUST_LOG"], soak.RS_LOG)


if __name__ == "__main__":
    unittest.main()
