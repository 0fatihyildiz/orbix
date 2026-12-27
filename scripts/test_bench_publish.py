from __future__ import annotations

import unittest

from scripts.bench.publish import NOISE_MS, page, render_scaling_note, require_linux


def frames(medians_ms: list[float]) -> list[dict]:
    return [
        {"panes": panes, "median_us": median * 1000, "p95_us": median * 1100}
        for panes, median in zip((1, 4, 16), medians_ms, strict=True)
    ]


CONTEXT = {
    "frames": frames([1.67, 1.76, 1.93]),
    "latency": {"calls": 200, "p50_ms": 0.92, "p95_ms": 2.07},
    "idle": {"panes": 10, "seconds": 10.0, "cpu_percent": 0.4},
    "hardware": {"cpu": "cpu", "cores": 4, "ram_gb": 7.7, "os": "Linux", "version": "orbix 1.0.0"},
}


class RenderScalingNote(unittest.TestCase):
    def test_the_conclusion_follows_the_medians(self):
        flat = render_scaling_note(frames([1.0, 1.2, 0.9]), "")
        self.assertIn("differ by at most 0.30 ms", flat)
        self.assertIn("within the noise", flat)

        steep = render_scaling_note(frames([1.0, 2.5, 6.0]), "")
        self.assertIn("differ by 5.00 ms", steep)
        self.assertIn("more than the noise", steep)
        self.assertNotIn("at most", steep)

    def test_the_noise_threshold_is_exclusive(self):
        at_threshold = render_scaling_note(frames([1.0, 1.0 + NOISE_MS, 1.0]), "")
        self.assertIn("more than the noise", at_threshold)

    def test_every_language_prints_the_measured_spread(self):
        for lang in ("", "ja", "zh-cn"):
            rendered = page(lang, {**CONTEXT, "shared_note": ""})
            self.assertIn("0.26", rendered, lang or "en")
            self.assertEqual(rendered.count("0.26"), 1, lang or "en")


class PlatformGuard(unittest.TestCase):
    def test_other_platforms_are_refused_with_the_reason(self):
        for platform in ("darwin", "win32", "cygwin", "freebsd"):
            with self.assertRaises(SystemExit) as refused:
                require_linux(platform)
            message = str(refused.exception)
            self.assertIn("Linux only", message)
            self.assertIn(platform, message)

    def test_linux_passes(self):
        self.assertIsNone(require_linux("linux"))


if __name__ == "__main__":
    unittest.main()
