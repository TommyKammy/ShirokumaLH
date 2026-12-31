"""Run in a fresh environment with dbt-shirokumalh installed."""

import unittest
from unittest.mock import MagicMock, Mock, patch

from dbt.adapters.contracts.connection import ConnectionState
from dbt.adapters.factory import load_plugin
from dbt.adapters.shirokumalh import Connections, Profile
from dbt_common.exceptions import DbtRuntimeError


class AdapterTests(unittest.TestCase):
    def setUp(self):
        self.profile = Profile(
            database="GD", schema="S", port=4000, warehouse="WH", token="test-only"
        )

    def test_plugin(self):
        self.assertIs(load_plugin("shirokumalh"), Profile)
        self.assertNotIn("test-only", repr(self.profile))
        self.assertNotIn("token", self.profile._connection_keys())

    @patch("shirokumalh.connect")
    def test_open_once(self, connect):
        conn = Mock(credentials=self.profile, state=ConnectionState.INIT)
        Connections.open(conn)
        Connections.open(conn)
        connect.assert_called_once_with("http://127.0.0.1:4000", token="test-only")
        cursor = connect.return_value.cursor.return_value.__enter__.return_value
        self.assertEqual(
            [args.args[0] for args in cursor.execute.call_args_list],
            ['USE WAREHOUSE "WH"', 'USE SCHEMA "GD"."S"'],
        )
        self.assertEqual(conn.state, ConnectionState.OPEN)

    @patch("shirokumalh.connect")
    def test_failed_schema_selection_closes_handle(self, connect):
        conn = Mock(credentials=self.profile, state=ConnectionState.INIT)
        cursor = connect.return_value.cursor.return_value.__enter__.return_value
        cursor.execute.side_effect = [None, ValueError("unknown schema")]
        with self.assertRaisesRegex(ValueError, "unknown schema"):
            Connections.open(conn)
        connect.return_value.close.assert_called_once()
        self.assertEqual(conn.state, ConnectionState.FAIL)

    def test_duplicate_labels(self):
        manager = object.__new__(Connections)
        manager.get_thread_connection = MagicMock()
        cursor = manager.get_thread_connection.return_value.handle.cursor.return_value.__enter__.return_value
        cursor.description = [("x",), ("X",)]
        with self.assertRaisesRegex(DbtRuntimeError, "distinct"):
            manager.execute("select 1 as x,2 as X", fetch=True)
