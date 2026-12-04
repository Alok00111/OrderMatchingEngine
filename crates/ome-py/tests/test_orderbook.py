import pytest

import ome


def trades(events):
    return [(e["maker"], e["price"], e["qty"]) for e in events if e["type"] == "trade"]


def test_resting_and_matching():
    book = ome.OrderBook()
    assert book.limit(1, "sell", 101, 10) == [
        {"type": "accepted", "id": 1},
        {"type": "rested", "id": 1, "price": 101, "qty": 10},
    ]
    events = book.limit(2, "buy", 101, 4)
    assert trades(events) == [(1, 101, 4)]
    assert book.best_ask() == (101, 6)
    assert book.best_bid() is None
    assert len(book) == 1


def test_price_time_priority():
    book = ome.OrderBook()
    book.limit(1, "sell", 102, 5)
    book.limit(2, "sell", 101, 5)
    book.limit(3, "sell", 101, 5)
    assert trades(book.limit(4, "buy", 102, 12)) == [(2, 101, 5), (3, 101, 5), (1, 102, 2)]


def test_market_ioc_fok():
    book = ome.OrderBook()
    book.limit(1, "buy", 99, 3)
    events = book.market(2, "sell", 5)
    assert trades(events) == [(1, 99, 3)]
    assert events[-1] == {"type": "cancelled", "id": 2, "remaining": 2, "reason": "unfilled"}

    book.limit(3, "sell", 100, 2)
    fok = book.limit(4, "buy", 100, 5, tif="FOK")
    assert trades(fok) == []
    assert fok[-1]["reason"] == "fill_or_kill"
    assert len(book) == 1


def test_cancel_amend_depth_and_spread():
    book = ome.OrderBook()
    book.limit(1, "buy", 99, 5)
    book.limit(2, "buy", 98, 5)
    book.limit(3, "sell", 101, 5)
    assert book.spread() == 2
    assert book.depth("buy") == [(99, 5), (98, 5)]
    assert book.amend(1, 99, 2) == [{"type": "amended", "id": 1, "price": 99, "qty": 2}]
    assert book.order(1) == {"id": 1, "side": "buy", "price": 99, "qty": 2}
    assert book.cancel(1)[0]["reason"] == "user_requested"
    assert book.cancel(1) == [{"type": "rejected", "id": 1, "reason": "unknown_order"}]
    assert "best_bid=5@98" in repr(book)


def test_bad_arguments_raise():
    book = ome.OrderBook()
    with pytest.raises(ValueError):
        book.limit(1, "sideways", 100, 1)
    with pytest.raises(ValueError):
        book.limit(1, "buy", 100, 1, tif="DAY")
