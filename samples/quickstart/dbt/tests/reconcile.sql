select sum(n) as bad_count from {{ ref('by_category').identifier }}
having coalesce(sum(n),0) <> (select count(*) from {{ ref('fact').identifier }})
    or coalesce(sum(priced),0) <> (select count(cents) from {{ ref('fact').identifier }})
    or coalesce(sum(total),0) <> (select coalesce(sum(cents),0) from {{ ref('fact').identifier }})
