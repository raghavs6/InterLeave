-- vulnshop's starting rows. reset.py loads them into the template, and reset_data()
-- loads them again after it empties the tables (D-070).
-- Coupons: SAVE10 for /redeem, SAFE10 for /redeem_safe.
INSERT INTO coupons (code) VALUES ('SAVE10'), ('SAFE10');
-- Products: 1 for /buy, 2 for /buy_safe. One left of each.
INSERT INTO products (id, stock) VALUES (1, 1), (2, 1);
-- Accounts: 1 -> 2 for /transfer, 3 -> 4 for /transfer_safe.
INSERT INTO accounts (id, balance) VALUES (1, 100), (2, 0), (3, 100), (4, 0);
-- Doctors: shift 'racy' for /oncall/leave, 'safe' for /oncall/leave_safe. Both on call.
INSERT INTO doctors (id, shift, on_call) VALUES (1, 'racy', true), (2, 'racy', true), (3, 'safe', true), (4, 'safe', true);
