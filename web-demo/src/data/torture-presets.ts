export interface TorturePreset {
  id: string
  code: string
  label: string
  database: 'employees' | 'northwind' | 'company' | 'university' | 'empty'
  badge: string
  sql: string
}

export const TORTURE_PRESETS: TorturePreset[] = [
  {
    id: 'recursive-window',
    code: '01',
    label: 'RECURSIVE CTE + WINDOW RANK',
    database: 'employees',
    badge: 'WITH RECURSIVE · OVER',
    sql: `-- 4-level recursive org traversal + partitioned window ranking in one pass
WITH RECURSIVE org_tree AS (
  SELECT
    employee_id,
    first_name || ' ' || last_name AS employee,
    department,
    title,
    salary,
    1 AS depth,
    first_name || ' ' || last_name AS chain
  FROM employees
  WHERE manager_id IS NULL

  UNION ALL

  SELECT
    e.employee_id,
    e.first_name || ' ' || e.last_name AS employee,
    e.department,
    e.title,
    e.salary,
    t.depth + 1 AS depth,
    t.chain || ' -> ' || e.first_name || ' ' || e.last_name AS chain
  FROM employees e
  INNER JOIN org_tree t ON e.manager_id = t.employee_id
)
SELECT
  depth,
  employee,
  department,
  salary,
  DENSE_RANK() OVER (PARTITION BY department ORDER BY salary DESC) AS dept_rank,
  chain
FROM org_tree
ORDER BY depth, salary DESC
LIMIT 14;`,
  },
  {
    id: 'indexed-eqp',
    code: '02',
    label: 'INDEXED JOIN + EQP X-RAY',
    database: 'northwind',
    badge: 'CREATE INDEX · EQP',
    sql: `-- Build composite index, then inspect [ QUERY PLAN / EQP ] & [ VM BYTECODE ]
CREATE INDEX IF NOT EXISTS idx_products_cat_price ON products(category_id, unit_price);

WITH category_rollup AS (
  SELECT
    c.category_id,
    c.category_name,
    COUNT(*) AS sku_count,
    ROUND(AVG(p.unit_price), 2) AS avg_price
  FROM categories c
  INNER JOIN products p ON p.category_id = c.category_id
  GROUP BY c.category_id, c.category_name
)
SELECT
  p.product_name,
  r.category_name,
  p.unit_price,
  r.avg_price,
  ROUND(p.unit_price - r.avg_price, 2) AS vs_category_avg
FROM products p
INNER JOIN category_rollup r ON r.category_id = p.category_id
WHERE p.category_id = 2 AND p.unit_price >= 15.0
ORDER BY p.unit_price DESC;`,
  },
  {
    id: 'window-frames',
    code: '03',
    label: 'WINDOW FRAMES · LAG / LEAD',
    database: 'employees',
    badge: 'ROWS BETWEEN · LAG',
    sql: `-- Sliding 3-row window frame + peer delta within Engineering
SELECT
  first_name || ' ' || last_name AS engineer,
  title,
  salary,
  LAG(salary) OVER (ORDER BY salary DESC) AS next_higher_band,
  ROUND(
    AVG(salary) OVER (
      ORDER BY salary DESC
      ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING
    ),
    0
  ) AS local_band_mean,
  ROUND(salary - AVG(salary) OVER (), 0) AS vs_eng_mean
FROM employees
WHERE department = 'Engineering'
ORDER BY salary DESC;`,
  },
  {
    id: 'mandelbrot-sql',
    code: '04',
    label: 'MANDELBROT IN SQL:1999',
    database: 'employees',
    badge: 'PURE RECURSIVE SQL',
    sql: `-- Pure SQL:1999 Mandelbrot set computed inside safe-Rust WebAssembly
WITH RECURSIVE
  xaxis(x) AS (
    SELECT -2.0
    UNION ALL
    SELECT x + 0.08 FROM xaxis WHERE x < 1.0
  ),
  yaxis(y) AS (
    SELECT -1.0
    UNION ALL
    SELECT y + 0.14 FROM yaxis WHERE y < 1.0
  ),
  m(iter, cx, cy, x, y) AS (
    SELECT 0, x, y, 0.0, 0.0 FROM xaxis CROSS JOIN yaxis
    UNION ALL
    SELECT iter + 1, cx, cy, x * x - y * y + cx, 2.0 * x * y + cy
    FROM m
    WHERE (x * x + y * y) < 4.0 AND iter < 24
  ),
  escaped AS (
    SELECT cx, cy, MAX(iter) AS max_iter
    FROM m
    GROUP BY cx, cy
  )
SELECT
  GROUP_CONCAT(
    SUBSTR(' .:-=+*#%@', CAST(max_iter / 3 AS INTEGER) + 1, 1),
    ''
  ) AS mandelbrot_scanline
FROM (SELECT cy, cx, max_iter FROM escaped ORDER BY cy, cx)
GROUP BY cy
ORDER BY cy;`,
  },
  {
    id: 'dml-view-tx',
    code: '05',
    label: 'DML · VIEW · ROLLBACK',
    database: 'employees',
    badge: 'UPDATE · DELETE · VIEW',
    sql: `-- Multi-statement transactional mutation, view query, and clean rollback
BEGIN TRANSACTION;

UPDATE employees
SET salary = ROUND(salary * 1.10, 2)
WHERE department = 'Engineering' AND manager_id = 5;

DELETE FROM employees
WHERE employee_id = 35;

CREATE VIEW IF NOT EXISTS backend_comp AS
SELECT
  employee_id,
  first_name || ' ' || last_name AS engineer,
  title,
  salary
FROM employees
WHERE manager_id = 5;

SELECT * FROM backend_comp ORDER BY salary DESC;

ROLLBACK;`,
  },
]
