from run import result_table


def test_identifiers():
    labels = ["ID", "id", "ID", "ID__2", "Order Date", 'a"b', "ID"]
    table = result_table([(k,) for k in labels], [tuple(range(7))])
    assert list(table.column_names) == [
        "ID",
        "id",
        "ID__3",
        "ID__2",
        "Order Date",
        'a"b',
        "ID__4",
    ]
    assert list(table.rows[0]) == list(range(7))
