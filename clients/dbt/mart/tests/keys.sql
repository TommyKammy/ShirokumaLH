select m.sold_month,m.category from {{ ref('monthly').identifier }} m
left join {{ ref('category_map').identifier }} c on m.category=c.category and m.code=c.code
group by m.sold_month,m.category having count(*)<>1 or count(c.code)<>1
