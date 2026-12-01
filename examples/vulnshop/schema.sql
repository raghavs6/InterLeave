-- vulnshop's tables. reset.py loads this and seed.sql into the template database
-- (D-069). Each bug pair has its own rows (see seed.sql), so a racy run and a safe
-- run never touch the same data. Test database only, never production.

-- Coupon pair (check-then-insert). SAVE10 is for /redeem, SAFE10 for /redeem_safe.
CREATE TABLE coupons (
    code text PRIMARY KEY,
    used boolean NOT NULL DEFAULT false
);
CREATE TABLE redemptions (
    id serial PRIMARY KEY,
    code text NOT NULL REFERENCES coupons (code)
);
-- The safe twin's fix: a coupon can appear here one time only.
CREATE TABLE redemptions_safe (
    id serial PRIMARY KEY,
    code text NOT NULL UNIQUE REFERENCES coupons (code)
);

-- Stock pair (oversell). Product 1 is for /buy, product 2 for /buy_safe. One left of each.
CREATE TABLE products (
    id int PRIMARY KEY,
    stock int NOT NULL
);
CREATE TABLE orders (
    id serial PRIMARY KEY,
    product_id int NOT NULL REFERENCES products (id)
);

-- Transfer pair (lost update). Accounts 1 -> 2 for /transfer, 3 -> 4 for /transfer_safe.
CREATE TABLE accounts (
    id int PRIMARY KEY,
    balance int NOT NULL
);

-- On-call pair (write skew). Shift 'racy' is for /oncall/leave, 'safe' for /oncall/leave_safe.
-- Rule: at least one doctor of each shift is on call.
CREATE TABLE doctors (
    id int PRIMARY KEY,
    shift text NOT NULL,
    on_call boolean NOT NULL
);
