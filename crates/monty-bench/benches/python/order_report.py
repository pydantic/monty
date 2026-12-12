# /// monty
# [bench]
# data = '../data/order_report.json'
# ///
# Join an order export to the product catalog and rank categories by gross profit.
# Prices and costs are in cents. Returns reverse both sales and cost of goods.
import json

export = json.loads(DATA)
products = {product['id']: product for product in export['products']}
profit = {}
for order in export['orders']:
    if order['status'] != 'paid':
        continue
    for item in order['items']:
        product = products[item['product']]
        category = product['category']
        units = item['quantity'] - item['returned']
        margin = item['price'] - product['cost']
        profit[category] = profit.get(category, 0) + units * margin

report = sorted(profit.items(), key=lambda pair: pair[1], reverse=True)
assert report == [('coffee', 4800), ('equipment', 3150), ('tea', 1690)]
