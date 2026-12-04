"""Walk through the engine from Python.

    cd crates/ome-py && maturin develop --release && python ../../examples/demo.py
"""
import ome

book = ome.OrderBook()

# Build a small book: three sellers, two buyers. Prices are in ticks (1 tick = $0.01).
book.limit(1, "sell", 10_050, 100)
book.limit(2, "sell", 10_060, 200)
book.limit(3, "sell", 10_050, 50)   # same price as #1 but later: queues behind it
book.limit(4, "buy", 10_000, 150)
book.limit(5, "buy", 9_990, 300)
print(book)
print("asks:", book.depth("sell"), " bids:", book.depth("buy"), " spread:", book.spread())

# An aggressive buyer sweeps the best ask level, then part of the next one.
print("\nBuy 200 up to 10_060:")
for event in book.limit(6, "buy", 10_060, 200):
    print("  ", event)

# Fill-or-kill: needs 1_000 but only 450 is offered at or below 10_060, so nothing trades.
print("\nFOK buy 1_000:")
for event in book.limit(7, "buy", 10_060, 1_000, tif="FOK"):
    print("  ", event)

print("\nFinal:", book)
