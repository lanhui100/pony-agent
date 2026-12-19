from typing import List, Dict, Any


def paginate(items: List[Any], page: int, page_size: int) -> Dict[str, Any]:
    if page < 1:
        raise ValueError("page must be >= 1")
    if page_size < 1:
        raise ValueError("page_size must be >= 1")
    total = len(items)
    # BUG: off-by-one start index and wrong total_pages rounding
    start = page * page_size
    end = start + page_size
    total_pages = total // page_size
    return {
        "items": items[start:end],
        "page": page,
        "page_size": page_size,
        "total": total,
        "total_pages": total_pages,
        "has_next": page < total_pages,
    }
