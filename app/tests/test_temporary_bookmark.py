import sys
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import Mock, patch


def load_controller():
    # Keep the real menu decorators and coordinates without starting Qt or loading a map.
    dependencies = {name: Mock() for name in (
        "PySide6.QtCore", "PySide6.QtGui", "PySide6.QtWidgets", "app.entities",
        "app.humanization_utils", "app.services", "app.objects_browser",
        "app.road_segments_browser", "app.bookmarks", "app.geometry_utils", "app.search",
        "app.search_indicator", "app.config_utils", "app.entity_utils",
        "app.controllers.interesting_entities_controller", "app.controllers.sound_controller",
    )}
    root = Path(__file__).resolve().parents[2]
    with patch.dict(sys.modules, dependencies):
        for name in ("app.latlon", "app.menu_service", "app.controllers.interactive_person_controller"):
            path = root.joinpath(*name.split(".")).with_suffix(".py")
            spec = spec_from_file_location(name, path)
            module = module_from_spec(spec)
            module._ = str
            sys.modules[name] = module
            spec.loader.exec_module(module)
        return module


class TemporaryBookmarkTests(unittest.TestCase):
    def setUp(self):
        self.app = load_controller()
        self.person = Mock(position=self.app.LatLon(1.25, -2.5), direction=270.5)
        self.controller = self.app.InteractivePersonController(self.person, None)
        self.speak = self.app.speech().speak

    def test_return_without_bookmark_gives_feedback_and_does_not_move(self):
        self.controller.return_to_temporary_bookmark()
        self.speak.assert_called_once()
        self.person.move_to.assert_not_called()
        self.person.set_direction.assert_not_called()

    def test_return_restores_a_snapshot_and_can_be_repeated(self):
        self.controller.set_temporary_bookmark()
        self.speak.assert_called_once()
        self.app.get_bookmark_name.assert_not_called()
        self.person.map.add_bookmark.assert_not_called()
        self.person.position.lat = 9
        self.person.direction = 0
        for _ in range(2):
            self.person.reset_mock()
            self.speak.reset_mock()
            self.controller.return_to_temporary_bookmark()
            self.person.move_to.assert_called_once_with(self.app.LatLon(1.25, -2.5), force=True)
            self.person.set_direction.assert_called_once_with(270.5)
            self.speak.assert_called_once()

    def test_setting_again_replaces_the_previous_bookmark(self):
        self.controller.set_temporary_bookmark()
        self.person.position = self.app.LatLon(0, 0)
        self.person.direction = 0
        self.controller.set_temporary_bookmark()
        self.controller.return_to_temporary_bookmark()
        self.person.move_to.assert_called_once_with(self.app.LatLon(0, 0), force=True)
        self.person.set_direction.assert_called_once_with(0)

    def test_return_during_automatic_walking_supersedes_the_search_report(self):
        self.controller.set_temporary_bookmark()
        self.speak.reset_mock()
        navigation = self.app.config().navigation
        navigation.step_length = 1
        navigation.stop_interesting_object_search_after = 5
        self.app.QApplication.processEvents.side_effect = self.controller.return_to_temporary_bookmark
        self.controller.do_forward_until_no_interesting()
        self.person.step_forward.assert_called_once_with()
        self.person.move_to.assert_called_once()
        self.speak.assert_called_once_with("Returned to the temporary bookmark.")

    def test_changing_area_clears_the_bookmark(self):
        self.controller.set_temporary_bookmark()
        other = Mock()
        self.controller.reset(other)
        self.controller.return_to_temporary_bookmark()
        other.move_to.assert_not_called()
        other.set_direction.assert_not_called()
