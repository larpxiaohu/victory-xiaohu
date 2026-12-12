import csv
import io
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

import mainwake


class MainwakeCsv(unittest.TestCase):
    def test_interval_is_signal_entry_to_wait_return(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "sample.log"
            log.write_text("mainwake hz=1000 lost=0 events=1:P:1:0 2:B:1:a 3:S:2:a 8:W:1:a 9:P:1:0")
            out = io.StringIO()
            with patch.object(sys, "argv", ["mainwake", str(log)]), redirect_stdout(out):
                mainwake.main()
        _, row = csv.DictReader(io.StringIO(out.getvalue()))
        self.assertEqual(row["signal_entry_to_wait_return_ms"], "5.0000")
        self.assertEqual(row["status"], "matched")


if __name__ == "__main__":
    unittest.main()
