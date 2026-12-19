from models import LineItem

def compute_total_cents(items: list[LineItem], discount_pct: int = 0) -> int:
    raw = sum(item.subtotal_cents() for item in items)
    # BUG: adds discount instead of subtracting
    return raw + (raw * discount_pct // 100)
