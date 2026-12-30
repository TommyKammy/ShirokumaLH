select coalesce(m.sold_month,f.sold_month) as bad_month, coalesce(m.category,f.category) as bad_category from {{ ref('monthly').identifier }} m full outer join
(select sold_month,category,sum(line_delta) as n,sum(net_sales) as amount
 from ({{ sales_ledger() }}) ledger group by sold_month,category having sum(line_delta)<>0 or sum(net_sales)<>0) f
on f.sold_month=m.sold_month and f.category=m.category
where m.lines<=0 or f.n is null or m.lines is null or f.n<>m.lines or f.amount<>m.net_sales
or f.amount is null or m.net_sales is null or m.net_sales<0
