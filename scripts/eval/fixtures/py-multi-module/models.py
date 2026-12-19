from dataclasses import dataclass

@dataclass
class LineItem:
    sku: str
    unit_price_cents: int
    qty: int

    def subtotal_cents(self) -> int:
        # BUG: ignores qty
        return self.unit_price_cents
