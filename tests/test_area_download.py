import sys
import tempfile
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import Mock, patch


def load_main_window():
    # Exercise the real callback without starting Qt, audio or the native map database.
    dependencies = {name: Mock() for name in (
        "osm_db", "app.latlon", "app.entities", "app.controllers", "app.area_selection",
        "app.services", "app.server_interaction", "app.changes_applier",
        "app.message_dialog", "app.size_utils",
    )}
    dependencies["PySide6.QtWidgets"] = Mock(QMainWindow=object)
    path = Path(__file__).resolve().parents[1] / "app" / "main_window.py"
    spec = spec_from_file_location("app.main_window", path)
    module = module_from_spec(spec)
    with patch.dict(sys.modules, dependencies):
        spec.loader.exec_module(module)
    return module


class AreaDownloadTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "area.db"
        self.module = load_main_window()
        self.module._ = str
        self.module.AreaDatabase.path_for.return_value = str(self.path)

    def report_failure(self):
        window = self.module.MainWindow.__new__(self.module.MainWindow)
        window.close = Mock()
        window._on_map_ready = Mock()
        window._download_database(42)
        window._on_download_finished(False)
        self.module.QMessageBox.warning.assert_called_once()
        window.close.assert_called_once_with()
        window._on_map_ready.assert_not_called()

    def test_failed_first_download_leaves_no_file(self):
        self.report_failure()
        self.assertFalse(self.path.exists())

    def test_failed_redownload_preserves_existing_map(self):
        original = b"previous map\x00\xff"
        self.path.write_bytes(original)
        self.report_failure()
        self.assertTrue(self.path.is_file())
        self.assertEqual(self.path.read_bytes(), original)
