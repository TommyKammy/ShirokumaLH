select m.category from {{ ref('monthly').identifier }} m full outer join
(select sold_month,category,count(*) as n,sum(net_sales) as amount
 from {{ source('raw','mart_sales').identifier }} group by sold_month,category) f
on f.sold_month=m.sold_month and f.category=m.category
where f.n is null or m.lines is null or f.n<>m.lines or f.amount<>m.net_sales
or f.amount is null or m.net_sales is null or m.net_sales<0
