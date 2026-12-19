def get_stock(db, sku):
    return db.get(sku, 0)
