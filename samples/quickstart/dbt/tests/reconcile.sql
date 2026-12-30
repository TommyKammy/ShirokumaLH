select sum(n) as bad_count from {{ ref('by_category').identifier }}
having coalesce(sum(n),0) <> (select count(*) from {{ ref('fact').identifier }})
