//! Fehu desk: cash against Runes, pay later, and an LP pool, all in USDC on Solana.
//!
//! Money rules the program enforces:
//! - A loan pays one commission, a share of its amount, taken once when it opens,
//!   and is repaid with exactly the amount borrowed.
//! - A plan's price (cost plus a markup set by its length) is fixed when it opens.
//! - Nothing grows with time. A late plan or an expired loan gets a grace period, then liquidation.
//! - Liquidation sells only enough to cover what is owed plus the liquidation fee and sends
//!   the rest back to the owner in the same transaction.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::sysvar::instructions as ix_sysvar;
use anchor_lang::Discriminator;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{
    burn, close_account, mint_to, transfer_checked, Burn, CloseAccount, Mint, MintTo,
    TokenAccount, TokenInterface, TransferChecked,
};

pub mod errors;
pub mod math;
pub mod pool;
pub mod state;

use errors::DeskError;
use state::*;

declare_id!("FehujV8smPJ8XQ8wuWvzhgibsnRyJtXyHGqbowLs1Efk");

// Who to reach about a security issue, readable from the deployed program by explorers and researchers.
#[cfg(not(feature = "no-entrypoint"))]
solana_security_txt::security_txt! {
    name: "Fehu",
    project_url: "https://fehurune.fun",
    contacts: "link:https://x.com/FehuEtchy,link:https://fehurune.fun/.well-known/security.txt",
    policy: "https://fehurune.fun/.well-known/security.txt",
    preferred_languages: "en"
}

// ------------------------------------------------------------------------------------ events

#[event]
pub struct LoanOpened {
    pub id: u64,
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub principal: u64,
    pub fee: u64,
    pub price_pico: u64,
    pub due_at: i64,
}

#[event]
pub struct PlanOpened {
    pub id: u64,
    pub owner: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub cost: u64,
    pub markup: u64,
    pub price: u64,
    pub down_payment: u64,
    pub weeks: u8,
    pub price_pico: u64,
}

#[event]
pub struct Repayment {
    pub id: u64,
    pub owner: Pubkey,
    pub amount: u64,
    pub to_treasury: u64,
    pub to_pool: u64,
    pub closed: bool,
}

#[event]
pub struct Liquidated {
    pub id: u64,
    pub owner: Pubkey,
    pub price_pico: u64,
    pub sold: u64,
    pub proceeds: u64,
    pub to_debt: u64,
    pub to_fee: u64,
    pub cash_to_owner: u64,
    pub runes_to_owner: u64,
    pub shortfall: u64,
    pub from_buffer: u64,
}

#[event]
pub struct PoolMoved {
    pub lp: Pubkey,
    pub deposit: bool,
    pub assets: u64,
    pub shares: u64,
}

#[event]
pub struct RevenueSwept {
    pub to: Pubkey,
    pub amount: u64,
}

// ------------------------------------------------------------------------------------ helpers

/// The loan pricing in force: the commission rate and the smallest loan. A stored commission above the cap is
/// the flat fee from before, so until the settings are saved again both come from the defaults.
fn loan_pricing(p: &Params) -> (u16, u64) {
    if p.commission_bps > MAX_COMMISSION_BPS {
        (DEFAULT_COMMISSION_BPS, DEFAULT_MIN_LOAN)
    } else {
        (p.commission_bps as u16, p.min_loan)
    }
}

fn validate(p: &Params) -> Result<()> {
    let ok = (1_000..=3_500).contains(&p.max_ltv_bps)
        && (4_000..=8_000).contains(&p.loan_liquidation_bps)
        && p.loan_liquidation_bps > p.max_ltv_bps + 1_000
        && (7_000..=9_500).contains(&p.plan_liquidation_bps)
        && p.commission_bps <= MAX_COMMISSION_BPS
        && p.min_loan > 0
        && (7..=365).contains(&p.loan_term_days)
        && (1..=30).contains(&p.grace_days)
        && p.liquidation_fee_bps <= 1_000
        && (2_500..=9_000).contains(&p.down_payment_bps)
        && p.markup_bps.iter().all(|m| *m <= 2_000)
        && p.min_purchase > 0
        && p.min_purchase <= p.max_purchase
        && p.lp_markup_share_bps <= 10_000
        && p.lp_fee_share_bps <= 10_000
        && p.liquidation_haircut_bps <= 3_000
        && p.max_slippage_bps <= 3_000
        && p.lock_slippage_bps <= 1_500
        && p.buffer_share_bps as u32 + p.buyback_share_bps as u32 <= 10_000
        && (500..=5_000).contains(&p.price_move_bps)
        && (60..=3_600).contains(&p.price_window_secs)
        && (300..=3_000).contains(&p.pool_band_bps)
        && (3_600..=86_400).contains(&p.cap_max_age_secs);
    require!(ok, DeskError::BadParams);
    Ok(())
}

fn check_price(ts: i64, price_pico: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    require!(price_pico > 0, DeskError::NoPrice);
    require!(ts <= now + 30 && now - ts <= PRICE_MAX_AGE, DeskError::StalePrice);
    Ok(())
}

/// The price guard. A reported price must sit close to the pool price the program reads itself, and
/// may not move further from the anchor price than the allowed step per window. The anchor only moves
/// once a window has passed, so a run of small steps cannot walk the price away.
fn guard_price(col: &mut Collateral, p: &Params, price_pico: u64, now: i64, pools: &[AccountInfo]) -> Result<()> {
    let pool_price = pool::path_price(&col.hops, col.decimals, pools)?;
    let off = price_pico.abs_diff(pool_price) as u128;
    require!(off * BPS as u128 <= pool_price as u128 * p.pool_band_bps as u128, DeskError::PriceOffPool);
    if col.ref_time == 0 {
        col.ref_price = price_pico;
        col.ref_time = now;
        return Ok(());
    }
    let age = (now - col.ref_time).max(0) as u64;
    let window = p.price_window_secs as u64;
    let steps = (age / window).max(1) as u128;
    let allowed = col.ref_price as u128 * p.price_move_bps as u128 * steps / BPS as u128;
    require!(price_pico.abs_diff(col.ref_price) as u128 <= allowed, DeskError::PriceMovedFast);
    if age >= window {
        col.ref_price = price_pico;
        col.ref_time = now;
    }
    Ok(())
}

/// Most one wallet may borrow at this treasury size: from the admin's steps if they have stored any,
/// from the built-in ones otherwise.
fn wallet_limit(tiers: &AccountInfo, treasury: u64) -> Result<u64> {
    if tiers.owner != &crate::ID || tiers.data_is_empty() {
        return Ok(limit_for(&DEFAULT_TIERS, treasury));
    }
    let data = tiers.try_borrow_data()?;
    let t = LoanTiers::try_deserialize(&mut &data[..])?;
    Ok(limit_for(&t.tiers[..(t.count as usize).min(MAX_TIERS)], treasury))
}

/// Adds up what the wallet still owes on its open loans and forgets the ones that have closed.
/// Every loan on the wallet's list must be passed in, in order, so none can be left out.
fn open_loan_total(b: &mut Borrower, accounts: &[AccountInfo]) -> Result<u64> {
    let n = b.count as usize;
    require!(accounts.len() >= n, DeskError::LoansMissing);
    let mut kept = [0u64; MAX_OPEN_LOANS];
    let mut k = 0;
    let mut total = 0u64;
    for i in 0..n {
        let info = &accounts[i];
        require!(info.owner == &crate::ID, DeskError::LoansMissing);
        let data = info.try_borrow_data()?;
        let pos = Position::try_deserialize(&mut &data[..])?;
        // A position's address comes from its id, so the id alone identifies it.
        require!(pos.id == b.loans[i], DeskError::LoansMissing);
        if pos.kind == KIND_LOAN && pos.owner == b.owner && (pos.status == STATUS_ACTIVE || pos.status == STATUS_LIQUIDATING) {
            total = total.checked_add(pos.principal_outstanding).ok_or(DeskError::MathOverflow)?;
            kept[k] = pos.id;
            k += 1;
        }
    }
    b.loans = kept;
    b.count = k as u8;
    Ok(total)
}

/// Fails unless a later instruction in this transaction is `disc` on this program and names `key`.
fn require_later(ixs: &AccountInfo, disc: &[u8], key: &Pubkey) -> Result<()> {
    let current = ix_sysvar::load_current_index_checked(ixs)? as usize;
    let mut i = current + 1;
    while let Ok(ix) = ix_sysvar::load_instruction_at_checked(i, ixs) {
        if ix.program_id == crate::ID
            && ix.data.starts_with(disc)
            && ix.accounts.iter().any(|a| a.pubkey == *key)
        {
            return Ok(());
        }
        i += 1;
    }
    err!(DeskError::MissingPair)
}

/// Only plain mints, or Token-2022 mints whose only extensions are metadata.
/// Token-2022 layout: 82-byte mint, padding to 165, one account-type byte, then
/// type (u16) / length (u16) / value records.
fn check_mint_extensions(mint: &AccountInfo) -> Result<()> {
    if mint.owner == &anchor_spl::token::ID {
        return Ok(());
    }
    require!(mint.owner == &anchor_spl::token_2022::ID, DeskError::CollateralDisabled);
    const METADATA_POINTER: u16 = 18;
    const TOKEN_METADATA: u16 = 19;
    let data = mint.try_borrow_data()?;
    if data.len() <= 82 {
        return Ok(());
    }
    require!(data.len() > 166 && data[165] == 1, DeskError::CollateralDisabled);
    let mut i = 166;
    while i + 4 <= data.len() {
        let kind = u16::from_le_bytes([data[i], data[i + 1]]);
        let len = u16::from_le_bytes([data[i + 2], data[i + 3]]) as usize;
        if kind == 0 {
            break; // uninitialized tail
        }
        require!(kind == METADATA_POINTER || kind == TOKEN_METADATA, DeskError::CollateralDisabled);
        i += 4 + len;
    }
    Ok(())
}

macro_rules! config_seeds {
    ($config:expr) => {
        &[&[b"config".as_ref(), &[$config.bump]][..]]
    };
}

fn move_tokens<'info>(
    program: &Interface<'info, TokenInterface>,
    from: AccountInfo<'info>,
    to: AccountInfo<'info>,
    authority: AccountInfo<'info>,
    mint: &InterfaceAccount<'info, Mint>,
    amount: u64,
    signer: Option<&[&[&[u8]]]>,
) -> Result<()> {
    if amount == 0 {
        return Ok(());
    }
    let accounts = TransferChecked { from, to, authority, mint: mint.to_account_info() };
    let ctx = match signer {
        Some(s) => CpiContext::new_with_signer(program.to_account_info(), accounts, s),
        None => CpiContext::new(program.to_account_info(), accounts),
    };
    transfer_checked(ctx, amount, mint.decimals)
}

// ------------------------------------------------------------------------------------ program

#[program]
pub mod fehu_desk {
    use super::*;

    pub fn initialize(
        ctx: Context<Initialize>,
        params: Params,
        oracle: Pubkey,
        keeper: Pubkey,
        buyback: Pubkey,
        cold: Pubkey,
    ) -> Result<()> {
        validate(&params)?;
        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.oracle = oracle;
        c.keeper = keeper;
        c.buyback = buyback;
        c.cold = cold;
        c.usdc_mint = ctx.accounts.usdc_mint.key();
        c.share_mint = ctx.accounts.share_mint.key();
        c.params = params;
        c.bump = ctx.bumps.config;
        c.treasury_bump = ctx.bumps.treasury_vault;
        c.pool_bump = ctx.bumps.pool_vault;
        c.share_bump = ctx.bumps.share_mint;
        Ok(())
    }

    // ---------------------------------------------------------------- admin

    pub fn set_params(ctx: Context<Admin>, params: Params) -> Result<()> {
        validate(&params)?;
        ctx.accounts.config.params = params;
        Ok(())
    }

    pub fn set_paused(ctx: Context<Admin>, paused: bool) -> Result<()> {
        ctx.accounts.config.paused = paused;
        Ok(())
    }

    pub fn set_roles(ctx: Context<Admin>, oracle: Pubkey, keeper: Pubkey, buyback: Pubkey, cold: Pubkey) -> Result<()> {
        let c = &mut ctx.accounts.config;
        c.oracle = oracle;
        c.keeper = keeper;
        c.buyback = buyback;
        c.cold = cold;
        Ok(())
    }

    /// The $FEHU mint can be set once and never changed.
    pub fn set_fehu_mint(ctx: Context<Admin>, mint: Pubkey) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.fehu_mint == Pubkey::default(), DeskError::AlreadySet);
        require!(mint != Pubkey::default(), DeskError::WrongMint);
        c.fehu_mint = mint;
        Ok(())
    }

    pub fn propose_admin(ctx: Context<Admin>, next: Pubkey) -> Result<()> {
        ctx.accounts.config.pending_admin = next;
        Ok(())
    }

    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        c.admin = c.pending_admin;
        c.pending_admin = Pubkey::default();
        Ok(())
    }

    /// Creates the safety buffer vault. Run once, right after `initialize`.
    pub fn init_buffer(ctx: Context<InitBuffer>) -> Result<()> {
        ctx.accounts.config.buffer_bump = ctx.bumps.buffer_vault;
        Ok(())
    }

    /// A service wallet records the market price. It passes the same guard as every other price, and
    /// keeps the guard's anchor fresh between loans.
    pub fn post_price(ctx: Context<Service>, price_pico: u64, price_ts: i64) -> Result<()> {
        check_price(price_ts, price_pico)?;
        let now = Clock::get()?.unix_timestamp;
        let p = ctx.accounts.config.params;
        guard_price(&mut ctx.accounts.collateral, &p, price_pico, now, ctx.remaining_accounts)
    }

    /// A service wallet records how much of this Rune can be sold within the impact limit.
    /// Total debt against the Rune stays under this figure.
    pub fn set_liquidity_cap(ctx: Context<Service>, cap: u64) -> Result<()> {
        let col = &mut ctx.accounts.collateral;
        col.liquidity_cap = cap;
        col.liquidity_cap_at = Clock::get()?.unix_timestamp;
        Ok(())
    }

    /// The admin's own steps for the per-wallet loan limit. They replace the built-in ones.
    pub fn set_loan_tiers(ctx: Context<SetTiers>, tiers: Vec<Tier>) -> Result<()> {
        require!(!tiers.is_empty() && tiers.len() <= MAX_TIERS, DeskError::BadTiers);
        require!(tiers[0].min_treasury == 0, DeskError::BadTiers);
        for (i, t) in tiers.iter().enumerate() {
            require!((1..=10_000).contains(&t.share_bps), DeskError::BadTiers);
            require!(i == 0 || t.min_treasury > tiers[i - 1].min_treasury, DeskError::BadTiers);
        }
        let stored = &mut ctx.accounts.tiers;
        stored.tiers = [Tier::default(); MAX_TIERS];
        stored.tiers[..tiers.len()].copy_from_slice(&tiers);
        stored.count = tiers.len() as u8;
        stored.bump = ctx.bumps.tiers;
        Ok(())
    }

    pub fn add_collateral(ctx: Context<AddCollateral>, max_exposure: u64, hops: [Hop; 2]) -> Result<()> {
        check_mint_extensions(&ctx.accounts.mint.to_account_info())?;
        let col = &mut ctx.accounts.collateral;
        col.mint = ctx.accounts.mint.key();
        col.decimals = ctx.accounts.mint.decimals;
        col.enabled = true;
        col.max_exposure = max_exposure;
        col.hops = hops;
        col.bump = ctx.bumps.collateral;
        Ok(())
    }

    pub fn update_collateral(ctx: Context<UpdateCollateral>, enabled: bool, max_exposure: u64, hops: [Hop; 2]) -> Result<()> {
        let col = &mut ctx.accounts.collateral;
        col.enabled = enabled;
        col.max_exposure = max_exposure;
        col.hops = hops;
        Ok(())
    }

    // ---------------------------------------------------------------- treasury

    pub fn fund_treasury(ctx: Context<FundTreasury>, amount: u64) -> Result<()> {
        let a = &ctx.accounts;
        move_tokens(
            &a.token_program,
            a.funder_usdc.to_account_info(),
            a.treasury_vault.to_account_info(),
            a.funder.to_account_info(),
            &a.usdc_mint,
            amount,
            None,
        )?;
        let c = &mut ctx.accounts.config;
        c.treasury_idle = c.treasury_idle.checked_add(amount).ok_or(DeskError::MathOverflow)?;
        Ok(())
    }

    /// The admin can take back treasury capital that is not lent out. Revenue stays for the buyback.
    pub fn withdraw_treasury(ctx: Context<WithdrawTreasury>, amount: u64) -> Result<()> {
        let c = &ctx.accounts.config;
        require!(amount <= c.treasury_idle, DeskError::InsufficientLiquidity);
        move_tokens(
            &ctx.accounts.token_program,
            ctx.accounts.treasury_vault.to_account_info(),
            ctx.accounts.admin_usdc.to_account_info(),
            ctx.accounts.config.to_account_info(),
            &ctx.accounts.usdc_mint,
            amount,
            Some(config_seeds!(c)),
        )?;
        ctx.accounts.config.treasury_idle -= amount;
        Ok(())
    }

    /// The buyback wallet takes accumulated revenue to buy $FEHU. It cannot touch capital or LP money.
    pub fn sweep_revenue(ctx: Context<SweepRevenue>, amount: u64) -> Result<()> {
        let c = &ctx.accounts.config;
        require!(amount <= c.treasury_revenue, DeskError::InsufficientLiquidity);
        move_tokens(
            &ctx.accounts.token_program,
            ctx.accounts.treasury_vault.to_account_info(),
            ctx.accounts.buyback_usdc.to_account_info(),
            ctx.accounts.config.to_account_info(),
            &ctx.accounts.usdc_mint,
            amount,
            Some(config_seeds!(c)),
        )?;
        let c = &mut ctx.accounts.config;
        c.treasury_revenue -= amount;
        c.revenue_swept = c.revenue_swept.saturating_add(amount);
        emit!(RevenueSwept { to: ctx.accounts.buyback.key(), amount });
        Ok(())
    }

    // ---------------------------------------------------------------- LP pool

    pub fn deposit(ctx: Context<Deposit>, assets: u64) -> Result<()> {
        let c = &ctx.accounts.config;
        require!(!c.paused, DeskError::Paused);
        let supply = c.share_supply;
        if supply == 0 {
            require!(assets >= MIN_FIRST_DEPOSIT, DeskError::BelowMinimum);
        }
        let shares = math::shares_for_deposit(assets, supply, c.pool_assets())?;
        require!(shares > 0, DeskError::BelowMinimum);
        move_tokens(
            &ctx.accounts.token_program,
            ctx.accounts.lp_usdc.to_account_info(),
            ctx.accounts.pool_vault.to_account_info(),
            ctx.accounts.lp.to_account_info(),
            &ctx.accounts.usdc_mint,
            assets,
            None,
        )?;
        mint_to(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.to_account_info(),
                MintTo {
                    mint: ctx.accounts.share_mint.to_account_info(),
                    to: ctx.accounts.lp_shares.to_account_info(),
                    authority: ctx.accounts.config.to_account_info(),
                },
                config_seeds!(c),
            ),
            shares,
        )?;
        let c = &mut ctx.accounts.config;
        c.pool_idle = c.pool_idle.checked_add(assets).ok_or(DeskError::MathOverflow)?;
        c.share_supply = c.share_supply.checked_add(shares).ok_or(DeskError::MathOverflow)?;
        emit!(PoolMoved { lp: ctx.accounts.lp.key(), deposit: true, assets, shares });
        Ok(())
    }

    /// Burn shares for their part of the pool. Only USDC not tied up in plans can leave.
    pub fn withdraw(ctx: Context<Withdraw>, shares: u64) -> Result<()> {
        let c = &ctx.accounts.config;
        require!(shares <= c.share_supply, DeskError::InsufficientLiquidity);
        let assets = math::assets_for_shares(shares, c.share_supply, c.pool_assets())?;
        require!(assets > 0, DeskError::BelowMinimum);
        require!(assets <= c.pool_idle, DeskError::InsufficientLiquidity);
        burn(
            CpiContext::new(
                ctx.accounts.token_program.to_account_info(),
                Burn {
                    mint: ctx.accounts.share_mint.to_account_info(),
                    from: ctx.accounts.lp_shares.to_account_info(),
                    authority: ctx.accounts.lp.to_account_info(),
                },
            ),
            shares,
        )?;
        move_tokens(
            &ctx.accounts.token_program,
            ctx.accounts.pool_vault.to_account_info(),
            ctx.accounts.lp_usdc.to_account_info(),
            ctx.accounts.config.to_account_info(),
            &ctx.accounts.usdc_mint,
            assets,
            Some(config_seeds!(c)),
        )?;
        let c = &mut ctx.accounts.config;
        c.pool_idle -= assets;
        c.share_supply -= shares;
        emit!(PoolMoved { lp: ctx.accounts.lp.key(), deposit: false, assets, shares });
        Ok(())
    }

    // ---------------------------------------------------------------- cash against Runes

    pub fn open_loan(
        ctx: Context<OpenLoan>,
        amount: u64,
        principal: u64,
        price_pico: u64,
        price_ts: i64,
    ) -> Result<()> {
        check_price(price_ts, price_pico)?;
        let now = Clock::get()?.unix_timestamp;
        let p = ctx.accounts.config.params;
        guard_price(&mut ctx.accounts.collateral, &p, price_pico, now, ctx.remaining_accounts)?;
        let c = &ctx.accounts.config;
        let col = &ctx.accounts.collateral;
        require!(!c.paused, DeskError::Paused);
        require!(col.enabled, DeskError::CollateralDisabled);

        let value = math::value(amount, col.decimals, price_pico)?;
        let (commission_bps, min_loan) = loan_pricing(&p);
        require!(principal >= min_loan, DeskError::BelowMinimum);
        require!(principal <= math::bps_of(value, p.max_ltv_bps), DeskError::AboveMaximum);
        // Per Rune: total debt stays under what the market can absorb.
        require!(now - col.liquidity_cap_at <= p.cap_max_age_secs as i64, DeskError::CapStale);
        require!(col.exposure + principal <= col.liquidity_cap, DeskError::ExposureLimit);
        // Per wallet: all of its open loans together stay under its limit, a share of the treasury that never falls at a step.
        let treasury = c.treasury_idle + c.treasury_lent;
        let limit = wallet_limit(&ctx.accounts.tiers.to_account_info(), treasury)?;
        let borrower = &mut ctx.accounts.borrower;
        if borrower.owner == Pubkey::default() {
            borrower.owner = ctx.accounts.owner.key();
            borrower.bump = ctx.bumps.borrower;
        }
        let loans = ctx.remaining_accounts.get(pool::accounts_used(&col.hops)..).unwrap_or(&[]);
        let commission = math::bps_of(principal, commission_bps);
        let borrowed = open_loan_total(borrower, loans)?;
        require!(borrowed.checked_add(principal).ok_or(DeskError::MathOverflow)? <= limit, DeskError::WalletLimit);
        require!((borrower.count as usize) < MAX_OPEN_LOANS, DeskError::TooManyLoans);
        let slot = borrower.count as usize;
        borrower.loans[slot] = c.next_id;
        borrower.count += 1;
        require!(principal <= c.treasury_idle, DeskError::InsufficientLiquidity);

        // Runes into escrow, USDC out of the treasury. The commission stays behind: the borrower
        // receives the amount less the commission and owes the amount, nothing more, whenever it is repaid.
        let shares = c.split(commission);
        let a = &ctx.accounts;
        move_tokens(
            &a.rune_program,
            a.owner_runes.to_account_info(),
            a.escrow.to_account_info(),
            a.owner.to_account_info(),
            &a.mint,
            amount,
            None,
        )?;
        move_tokens(
            &a.usdc_program,
            a.treasury_vault.to_account_info(),
            a.owner_usdc.to_account_info(),
            a.config.to_account_info(),
            &a.usdc_mint,
            principal - commission,
            Some(config_seeds!(c)),
        )?;
        move_tokens(
            &a.usdc_program,
            a.treasury_vault.to_account_info(),
            a.buffer_vault.to_account_info(),
            a.config.to_account_info(),
            &a.usdc_mint,
            shares.buffer,
            Some(config_seeds!(c)),
        )?;

        let id = c.next_id;
        let pos = &mut ctx.accounts.position;
        pos.id = id;
        pos.kind = KIND_LOAN;
        pos.status = STATUS_ACTIVE;
        pos.owner = ctx.accounts.owner.key();
        pos.mint = col.mint;
        pos.decimals = col.decimals;
        pos.amount = amount;
        pos.principal = principal;
        pos.principal_outstanding = principal;
        pos.fee = commission;
        pos.total = principal;
        pos.exposure = principal;
        pos.opened_at = now;
        pos.due_at = now + p.loan_term_days as i64 * DAY;
        pos.grace_days = p.grace_days;
        pos.liquidation_bps = p.loan_liquidation_bps;
        pos.liquidation_fee_bps = p.liquidation_fee_bps;
        pos.haircut_bps = p.liquidation_haircut_bps;
        pos.max_slippage_bps = p.max_slippage_bps;
        pos.lp_share_bps = p.lp_fee_share_bps;
        pos.lp_fee_share_bps = p.lp_fee_share_bps;
        pos.bump = ctx.bumps.position;
        pos.escrow_bump = ctx.bumps.escrow;

        let c = &mut ctx.accounts.config;
        c.next_id += 1;
        c.treasury_idle -= principal;
        c.treasury_lent += principal;
        c.book(&shares);
        ctx.accounts.collateral.exposure += principal;
        ctx.accounts.collateral.loan_exposure += principal;

        emit!(LoanOpened {
            id,
            owner: ctx.accounts.owner.key(),
            mint: ctx.accounts.mint.key(),
            amount,
            principal,
            fee: commission,
            price_pico,
            due_at: ctx.accounts.position.due_at,
        });
        Ok(())
    }

    /// Repay the amount borrowed and take the Runes back. The commission was taken when the loan opened.
    pub fn repay_loan(ctx: Context<Repay>) -> Result<()> {
        let pos = &ctx.accounts.position;
        require!(pos.kind == KIND_LOAN && pos.status == STATUS_ACTIVE, DeskError::BadStatus);
        let principal = pos.principal_outstanding;
        // Zero for every loan opened under the commission. A loan from before it still owes its flat fee here.
        let fee = pos.total.saturating_sub(principal);
        let lp_cut = ctx.accounts.config.lp_cut(fee, pos.lp_fee_share_bps);
        let shares = ctx.accounts.config.split(fee - lp_cut);
        let to_treasury = principal + fee - lp_cut;

        let a = &ctx.accounts;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.treasury_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, to_treasury - shares.buffer, None)?;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.buffer_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, shares.buffer, None)?;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.pool_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, lp_cut, None)?;
        release_escrow(a, pos.amount)?;

        let c = &mut ctx.accounts.config;
        c.treasury_idle += principal;
        c.treasury_lent -= principal;
        c.book(&shares);
        c.pool_idle += lp_cut;
        let col = &mut ctx.accounts.collateral;
        col.exposure = col.exposure.saturating_sub(ctx.accounts.position.exposure);
        col.loan_exposure = col.loan_exposure.saturating_sub(ctx.accounts.position.exposure);

        let pos = &mut ctx.accounts.position;
        pos.paid = pos.total;
        pos.principal_outstanding = 0;
        pos.status = STATUS_REPAID;
        pos.closed_at = Clock::get()?.unix_timestamp;
        emit!(Repayment { id: pos.id, owner: pos.owner, amount: pos.total, to_treasury, to_pool: lp_cut, closed: true });
        Ok(())
    }

    // ---------------------------------------------------------------- pay later

    /// Opens a plan. The pool sends `cost - down payment` to the buyer, who swaps `cost` USDC
    /// into the Rune in this same transaction; `lock_plan` must follow and puts the Runes in escrow.
    pub fn open_plan(
        ctx: Context<OpenPosition>,
        weeks: u8,
        cost: u64,
        min_amount: u64,
        price_pico: u64,
        price_ts: i64,
    ) -> Result<()> {
        check_price(price_ts, price_pico)?;
        require_later(
            &ctx.accounts.instructions,
            crate::instruction::LockPlan::DISCRIMINATOR,
            &ctx.accounts.position.key(),
        )?;
        let now = Clock::get()?.unix_timestamp;
        let p = ctx.accounts.config.params;
        guard_price(&mut ctx.accounts.collateral, &p, price_pico, now, ctx.remaining_accounts)?;
        let c = &ctx.accounts.config;
        let col = &ctx.accounts.collateral;
        require!(!c.paused, DeskError::Paused);
        require!(col.enabled, DeskError::CollateralDisabled);

        let markup_bps = match weeks {
            4 => p.markup_bps[0],
            8 => p.markup_bps[1],
            12 => p.markup_bps[2],
            _ => return err!(DeskError::BadWeeks),
        };
        require!(cost >= p.min_purchase, DeskError::BelowMinimum);
        require!(cost <= p.max_purchase, DeskError::AboveMaximum);

        let markup = math::bps_of_ceil(cost, markup_bps)?;
        let price = cost + markup;
        let down = math::bps_of_ceil(price, p.down_payment_bps)?;
        let pool_out = cost - down;
        // The Runes locked must be worth the cost, less the lock slippage allowed.
        let locked_value = math::value(min_amount, col.decimals, price_pico)?;
        require!(
            locked_value >= math::bps_of(cost, (BPS as u16) - p.lock_slippage_bps),
            DeskError::LockShort
        );
        // Per Rune: total debt stays under what the market can absorb.
        require!(now - col.liquidity_cap_at <= p.cap_max_age_secs as i64, DeskError::CapStale);
        require!(col.exposure + pool_out <= col.liquidity_cap, DeskError::ExposureLimit);
        require!(pool_out <= c.pool_idle, DeskError::InsufficientLiquidity);

        let a = &ctx.accounts;
        move_tokens(
            &a.usdc_program,
            a.pool_vault.to_account_info(),
            a.owner_usdc.to_account_info(),
            a.config.to_account_info(),
            &a.usdc_mint,
            pool_out,
            Some(config_seeds!(c)),
        )?;

        let id = c.next_id;
        let pos = &mut ctx.accounts.position;
        pos.id = id;
        pos.kind = KIND_PLAN;
        pos.status = STATUS_PENDING;
        pos.owner = ctx.accounts.owner.key();
        pos.mint = col.mint;
        pos.decimals = col.decimals;
        pos.principal = pool_out;
        pos.principal_outstanding = pool_out;
        pos.fee = markup;
        pos.fee_bps = markup_bps;
        pos.total = price;
        pos.paid = down;
        pos.cost = cost;
        pos.down_payment = down;
        pos.weeks = weeks;
        pos.min_amount = min_amount;
        pos.exposure = pool_out;
        pos.opened_at = now;
        pos.grace_days = p.grace_days;
        pos.liquidation_bps = p.plan_liquidation_bps;
        pos.liquidation_fee_bps = p.liquidation_fee_bps;
        pos.haircut_bps = p.liquidation_haircut_bps;
        pos.max_slippage_bps = p.max_slippage_bps;
        pos.lp_share_bps = p.lp_markup_share_bps;
        pos.lp_fee_share_bps = p.lp_fee_share_bps;
        pos.bump = ctx.bumps.position;
        pos.escrow_bump = ctx.bumps.escrow;

        let c = &mut ctx.accounts.config;
        c.next_id += 1;
        c.pool_idle -= pool_out;
        c.pool_receivable += pool_out;
        ctx.accounts.collateral.exposure += pool_out;

        emit!(PlanOpened {
            id,
            owner: ctx.accounts.owner.key(),
            mint: ctx.accounts.mint.key(),
            amount: min_amount,
            cost,
            markup,
            price,
            down_payment: down,
            weeks,
            price_pico,
        });
        Ok(())
    }

    /// Puts the bought Runes in escrow. Only valid in the transaction that opened the plan.
    pub fn lock_plan(ctx: Context<LockPlan>, amount: u64) -> Result<()> {
        let pos = &ctx.accounts.position;
        require!(pos.kind == KIND_PLAN && pos.status == STATUS_PENDING, DeskError::BadStatus);
        // The purchase is delivered straight into the escrow, so every Rune bought is locked.
        // `amount` also moves in Runes that landed in the owner's own account instead.
        if amount > 0 {
            let a = &ctx.accounts;
            move_tokens(&a.rune_program, a.owner_runes.to_account_info(), a.escrow.to_account_info(), a.owner.to_account_info(), &a.mint, amount, None)?;
        }
        ctx.accounts.escrow.reload()?;
        let locked = ctx.accounts.escrow.amount;
        let pos = &mut ctx.accounts.position;
        require!(locked >= pos.min_amount, DeskError::LockShort);
        pos.amount = locked;
        pos.status = STATUS_ACTIVE;
        Ok(())
    }

    /// Pay any part of what is owed. Principal is paid back to the pool first, then the markup,
    /// which is split between LPs and the treasury. The Runes are released when the plan is paid off.
    pub fn pay_plan(ctx: Context<Repay>, amount: u64) -> Result<()> {
        let pos = &ctx.accounts.position;
        require!(pos.kind == KIND_PLAN && pos.status == STATUS_ACTIVE, DeskError::BadStatus);
        require!(amount > 0, DeskError::BelowMinimum);
        require!(amount <= pos.owed(), DeskError::Overpay);
        let to_principal = amount.min(pos.principal_outstanding);
        let markup_part = amount - to_principal;
        let lp_markup = ctx.accounts.config.lp_cut(markup_part, pos.lp_share_bps);
        let to_treasury = markup_part - lp_markup;
        let shares = ctx.accounts.config.split(to_treasury);
        let to_pool = to_principal + lp_markup;
        let done = amount == pos.owed();

        let a = &ctx.accounts;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.pool_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, to_pool, None)?;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.treasury_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, to_treasury - shares.buffer, None)?;
        move_tokens(&a.usdc_program, a.owner_usdc.to_account_info(), a.buffer_vault.to_account_info(), a.owner.to_account_info(), &a.usdc_mint, shares.buffer, None)?;
        if done {
            release_escrow(a, pos.amount)?;
        }

        let c = &mut ctx.accounts.config;
        c.pool_idle += to_pool;
        c.pool_receivable -= to_principal;
        c.book(&shares);
        if done {
            let col = &mut ctx.accounts.collateral;
            col.exposure = col.exposure.saturating_sub(ctx.accounts.position.exposure);
        }
        let pos = &mut ctx.accounts.position;
        pos.paid += amount;
        pos.principal_outstanding -= to_principal;
        if done {
            pos.status = STATUS_REPAID;
            pos.closed_at = Clock::get()?.unix_timestamp;
        }
        emit!(Repayment { id: pos.id, owner: pos.owner, amount, to_treasury, to_pool, closed: done });
        Ok(())
    }

    // ---------------------------------------------------------------- liquidation

    /// The keeper takes only the Runes needed to cover the debt and the fee, sells them in this
    /// transaction, and `liquidate_settle` (which must follow) settles from the measured proceeds.
    pub fn liquidate_begin(ctx: Context<LiquidateBegin>, price_pico: u64, price_ts: i64) -> Result<()> {
        check_price(price_ts, price_pico)?;
        require_later(
            &ctx.accounts.instructions,
            crate::instruction::LiquidateSettle::DISCRIMINATOR,
            &ctx.accounts.position.key(),
        )?;
        let now = Clock::get()?.unix_timestamp;
        let p = ctx.accounts.config.params;
        guard_price(&mut ctx.accounts.collateral, &p, price_pico, now, ctx.remaining_accounts)?;
        let pos = &ctx.accounts.position;
        require!(pos.status == STATUS_ACTIVE, DeskError::BadStatus);

        let owed = pos.owed();
        let value = math::value(pos.amount, pos.decimals, price_pico)?;
        let underwater = math::ratio_bps(owed, value) >= pos.liquidation_bps as u64;
        let grace = pos.grace_days as i64 * DAY;
        let late = if pos.kind == KIND_LOAN {
            now >= pos.due_at + grace
        } else {
            pos.paid < pos.due_by(now - grace)
        };
        require!(underwater || late, DeskError::NotLiquidatable);

        let order = math::liquidation_order(owed, pos.amount, pos.decimals, price_pico, pos.liquidation_fee_bps, pos.haircut_bps)?;
        let sold_value = math::value(order.sell, pos.decimals, price_pico)?;
        let min_proceeds = math::bps_of(sold_value, (BPS as u16) - pos.max_slippage_bps);

        let usdc_before = ctx.accounts.keeper_usdc.amount;
        let runes_before = ctx.accounts.keeper_runes.amount;
        let a = &ctx.accounts;
        move_tokens(
            &a.rune_program,
            a.escrow.to_account_info(),
            a.keeper_runes.to_account_info(),
            a.config.to_account_info(),
            &a.mint,
            order.sell,
            Some(config_seeds!(a.config)),
        )?;

        let pos = &mut ctx.accounts.position;
        pos.status = STATUS_LIQUIDATING;
        pos.liq_sell = order.sell;
        pos.liq_fee = order.fee;
        pos.liq_price_pico = price_pico;
        pos.liq_min_proceeds = min_proceeds;
        pos.liq_keeper_usdc_before = usdc_before;
        pos.liq_keeper_runes_before = runes_before;
        Ok(())
    }

    pub fn liquidate_settle(ctx: Context<LiquidateSettle>) -> Result<()> {
        let pos = &ctx.accounts.position;
        require!(pos.status == STATUS_LIQUIDATING, DeskError::BadStatus);
        // Every Rune taken for the sale must be gone from the keeper's account.
        require!(ctx.accounts.keeper_runes.amount <= pos.liq_keeper_runes_before, DeskError::SaleIncomplete);
        let proceeds = ctx
            .accounts
            .keeper_usdc
            .amount
            .checked_sub(pos.liq_keeper_usdc_before)
            .ok_or(DeskError::SaleShort)?;
        require!(proceeds >= pos.liq_min_proceeds, DeskError::SaleShort);

        let owed = pos.owed();
        let s = math::settle(owed, pos.liq_fee, proceeds);
        let to_principal = s.to_debt.min(pos.principal_outstanding);
        let debt_fee_part = s.to_debt - to_principal; // markup (plan); nothing for a loan, its commission was taken at the start
        let lp_debt_fee = ctx.accounts.config.lp_cut(debt_fee_part, pos.lp_share_bps);
        let lp_liq_fee = ctx.accounts.config.lp_cut(s.to_fee, pos.lp_fee_share_bps);
        let revenue = (debt_fee_part - lp_debt_fee) + (s.to_fee - lp_liq_fee);
        let shares = ctx.accounts.config.split(revenue);
        // Capital the sale did not bring back is covered by the safety buffer first.
        let from_buffer = (pos.principal_outstanding - to_principal).min(ctx.accounts.config.buffer);
        let is_loan = pos.kind == KIND_LOAN;
        let to_treasury = revenue + if is_loan { to_principal } else { 0 };
        let to_pool = lp_debt_fee + lp_liq_fee + if is_loan { 0 } else { to_principal };
        let keep = pos.amount - pos.liq_sell;

        let a = &ctx.accounts;
        let keeper = a.keeper.to_account_info();
        move_tokens(&a.usdc_program, a.keeper_usdc.to_account_info(), a.treasury_vault.to_account_info(), keeper.clone(), &a.usdc_mint, to_treasury - shares.buffer, None)?;
        move_tokens(&a.usdc_program, a.keeper_usdc.to_account_info(), a.buffer_vault.to_account_info(), keeper.clone(), &a.usdc_mint, shares.buffer, None)?;
        let made_whole = if is_loan { a.treasury_vault.to_account_info() } else { a.pool_vault.to_account_info() };
        move_tokens(&a.usdc_program, a.buffer_vault.to_account_info(), made_whole, a.config.to_account_info(), &a.usdc_mint, from_buffer, Some(config_seeds!(a.config)))?;
        move_tokens(&a.usdc_program, a.keeper_usdc.to_account_info(), a.pool_vault.to_account_info(), keeper.clone(), &a.usdc_mint, to_pool, None)?;
        move_tokens(&a.usdc_program, a.keeper_usdc.to_account_info(), a.owner_usdc.to_account_info(), keeper, &a.usdc_mint, s.cash_to_owner, None)?;
        move_tokens(&a.rune_program, a.escrow.to_account_info(), a.owner_runes.to_account_info(), a.config.to_account_info(), &a.mint, keep, Some(config_seeds!(a.config)))?;
        close_account(CpiContext::new_with_signer(
            a.rune_program.to_account_info(),
            CloseAccount {
                account: a.escrow.to_account_info(),
                destination: a.owner.to_account_info(),
                authority: a.config.to_account_info(),
            },
            config_seeds!(a.config),
        ))?;

        let principal_outstanding = pos.principal_outstanding;
        let exposure = pos.exposure;
        let c = &mut ctx.accounts.config;
        c.book(&shares);
        c.buffer -= from_buffer;
        c.buffer_paid = c.buffer_paid.saturating_add(from_buffer);
        if is_loan {
            c.treasury_idle += to_principal + from_buffer;
            c.treasury_lent -= principal_outstanding;
            c.pool_idle += to_pool;
        } else {
            c.pool_idle += to_pool + from_buffer;
            c.pool_receivable -= principal_outstanding;
        }

        let col = &mut ctx.accounts.collateral;
        col.exposure = col.exposure.saturating_sub(exposure);
        if is_loan {
            col.loan_exposure = col.loan_exposure.saturating_sub(exposure);
        }

        let pos = &mut ctx.accounts.position;
        pos.paid += s.to_debt;
        pos.principal_outstanding = 0;
        pos.status = STATUS_LIQUIDATED;
        pos.closed_at = Clock::get()?.unix_timestamp;
        emit!(Liquidated {
            id: pos.id,
            owner: pos.owner,
            price_pico: pos.liq_price_pico,
            sold: pos.liq_sell,
            proceeds,
            to_debt: s.to_debt,
            to_fee: s.to_fee,
            cash_to_owner: s.cash_to_owner,
            runes_to_owner: keep,
            shortfall: s.shortfall,
            from_buffer,
        });
        Ok(())
    }
}

/// Send `amount` Runes from escrow to the owner and close the escrow, refunding its rent.
fn release_escrow<'info>(a: &Repay<'info>, amount: u64) -> Result<()> {
    move_tokens(
        &a.rune_program,
        a.escrow.to_account_info(),
        a.owner_runes.to_account_info(),
        a.config.to_account_info(),
        &a.mint,
        amount,
        Some(config_seeds!(a.config)),
    )?;
    close_account(CpiContext::new_with_signer(
        a.rune_program.to_account_info(),
        CloseAccount {
            account: a.escrow.to_account_info(),
            destination: a.owner.to_account_info(),
            authority: a.config.to_account_info(),
        },
        config_seeds!(a.config),
    ))
}

// ------------------------------------------------------------------------------------ accounts

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [b"config"], bump)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = admin, seeds = [b"treasury"], bump,
        token::mint = usdc_mint, token::authority = config, token::token_program = token_program)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init, payer = admin, seeds = [b"pool"], bump,
        token::mint = usdc_mint, token::authority = config, token::token_program = token_program)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init, payer = admin, seeds = [b"share"], bump,
        mint::decimals = 6, mint::authority = config, mint::token_program = token_program)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Admin<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin)]
    pub config: Box<Account<'info, Config>>,
}

#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    #[account(constraint = pending_admin.key() == config.pending_admin @ DeskError::NotAdmin)]
    pub pending_admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
}

#[derive(Accounts)]
pub struct AddCollateral<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin)]
    pub config: Box<Account<'info, Config>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = admin, space = 8 + Collateral::INIT_SPACE, seeds = [b"collateral", mint.key().as_ref()], bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct InitBuffer<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = admin, seeds = [b"buffer"], bump,
        token::mint = usdc_mint, token::authority = config, token::token_program = token_program)]
    pub buffer_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

/// For the price and liquidity updates the oracle and keeper wallets send.
#[derive(Accounts)]
pub struct Service<'info> {
    #[account(constraint = (service.key() == config.keeper || service.key() == config.oracle) @ DeskError::NotService)]
    pub service: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", collateral.mint.as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
}

#[derive(Accounts)]
pub struct UpdateCollateral<'info> {
    pub admin: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", collateral.mint.as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
}

#[derive(Accounts)]
pub struct FundTreasury<'info> {
    pub funder: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = usdc_mint, token::authority = funder)]
    pub funder_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct WithdrawTreasury<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = usdc_mint)]
    pub admin_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct SweepRevenue<'info> {
    pub buyback: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = buyback @ DeskError::NotBuyback, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = usdc_mint, token::authority = buyback)]
    pub buyback_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub lp: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint, has_one = share_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = usdc_mint, token::authority = lp)]
    pub lp_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = lp, associated_token::mint = share_mint, associated_token::authority = lp,
        associated_token::token_program = token_program)]
    pub lp_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"pool"], bump = config.pool_bump)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Withdraw<'info> {
    pub lp: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint, has_one = share_mint)]
    pub config: Box<Account<'info, Config>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut)]
    pub share_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, token::mint = usdc_mint, token::authority = lp)]
    pub lp_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = share_mint, token::authority = lp)]
    pub lp_shares: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"pool"], bump = config.pool_bump)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Interface<'info, TokenInterface>,
}

/// Shared by open_loan and open_plan.
#[derive(Accounts)]
pub struct SetTiers<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump, has_one = admin @ DeskError::NotAdmin)]
    pub config: Box<Account<'info, Config>>,
    #[account(init_if_needed, payer = admin, space = 8 + LoanTiers::INIT_SPACE, seeds = [b"tiers"], bump)]
    pub tiers: Box<Account<'info, LoanTiers>>,
    pub system_program: Program<'info, System>,
}

/// A loan. The pool accounts of the Rune's price path follow as remaining accounts, then every
/// loan on the wallet's list (`borrower.loans`), in order.
#[derive(Accounts)]
pub struct OpenLoan<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(constraint = oracle.key() == config.oracle @ DeskError::StalePrice)]
    pub oracle: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", mint.key().as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = owner, space = 8 + Position::INIT_SPACE,
        seeds = [b"position", config.next_id.to_le_bytes().as_ref()], bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(init, payer = owner, seeds = [b"escrow", position.key().as_ref()], bump,
        token::mint = mint, token::authority = config, token::token_program = rune_program)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = rune_program)]
    pub owner_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = owner, associated_token::mint = usdc_mint, associated_token::authority = owner,
        associated_token::token_program = usdc_program)]
    pub owner_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"buffer"], bump = config.buffer_bump)]
    pub buffer_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = owner, space = 8 + Borrower::INIT_SPACE, seeds = [b"borrower", owner.key().as_ref()], bump)]
    pub borrower: Box<Account<'info, Borrower>>,
    /// CHECK: the admin's limit steps, by address. It may not exist yet, and then the built-in steps apply.
    #[account(seeds = [b"tiers"], bump)]
    pub tiers: UncheckedAccount<'info>,
    pub rune_program: Interface<'info, TokenInterface>,
    pub usdc_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct OpenPosition<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(constraint = oracle.key() == config.oracle @ DeskError::StalePrice)]
    pub oracle: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", mint.key().as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(init, payer = owner, space = 8 + Position::INIT_SPACE,
        seeds = [b"position", config.next_id.to_le_bytes().as_ref()], bump)]
    pub position: Box<Account<'info, Position>>,
    #[account(init, payer = owner, seeds = [b"escrow", position.key().as_ref()], bump,
        token::mint = mint, token::authority = config, token::token_program = rune_program)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = rune_program)]
    pub owner_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = owner, associated_token::mint = usdc_mint, associated_token::authority = owner,
        associated_token::token_program = usdc_program)]
    pub owner_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"pool"], bump = config.pool_bump)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: the instructions sysvar, checked by address.
    #[account(address = ix_sysvar::ID)]
    pub instructions: UncheckedAccount<'info>,
    pub rune_program: Interface<'info, TokenInterface>,
    pub usdc_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct LockPlan<'info> {
    pub owner: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, has_one = owner @ DeskError::NotOwner, has_one = mint)]
    pub position: Box<Account<'info, Position>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"escrow", position.key().as_ref()], bump = position.escrow_bump)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = rune_program)]
    pub owner_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    pub rune_program: Interface<'info, TokenInterface>,
}

/// Shared by repay_loan and pay_plan.
#[derive(Accounts)]
pub struct Repay<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", mint.key().as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    #[account(mut, has_one = owner @ DeskError::NotOwner, has_one = mint)]
    pub position: Box<Account<'info, Position>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"escrow", position.key().as_ref()], bump = position.escrow_bump)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = owner, associated_token::mint = mint, associated_token::authority = owner,
        associated_token::token_program = rune_program)]
    pub owner_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = usdc_mint, token::authority = owner)]
    pub owner_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"pool"], bump = config.pool_bump)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"buffer"], bump = config.buffer_bump)]
    pub buffer_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub rune_program: Interface<'info, TokenInterface>,
    pub usdc_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct LiquidateBegin<'info> {
    #[account(constraint = keeper.key() == config.keeper @ DeskError::NotKeeper)]
    pub keeper: Signer<'info>,
    #[account(seeds = [b"config"], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", mint.key().as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    #[account(mut, has_one = mint)]
    pub position: Box<Account<'info, Position>>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"escrow", position.key().as_ref()], bump = position.escrow_bump)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = mint, token::authority = keeper, token::token_program = rune_program)]
    pub keeper_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(token::mint = config.usdc_mint, token::authority = keeper)]
    pub keeper_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: the instructions sysvar, checked by address.
    #[account(address = ix_sysvar::ID)]
    pub instructions: UncheckedAccount<'info>,
    pub rune_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct LiquidateSettle<'info> {
    #[account(mut, constraint = keeper.key() == config.keeper @ DeskError::NotKeeper)]
    pub keeper: Signer<'info>,
    #[account(mut, seeds = [b"config"], bump = config.bump, has_one = usdc_mint)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [b"collateral", mint.key().as_ref()], bump = collateral.bump)]
    pub collateral: Box<Account<'info, Collateral>>,
    #[account(mut, has_one = mint, has_one = owner)]
    pub position: Box<Account<'info, Position>>,
    /// CHECK: the position's owner, checked by has_one; receives the surplus and the escrow rent.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub usdc_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(mut, seeds = [b"escrow", position.key().as_ref()], bump = position.escrow_bump)]
    pub escrow: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = mint, token::authority = keeper, token::token_program = rune_program)]
    pub keeper_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, token::mint = usdc_mint, token::authority = keeper)]
    pub keeper_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = keeper, associated_token::mint = usdc_mint, associated_token::authority = owner,
        associated_token::token_program = usdc_program)]
    pub owner_usdc: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = keeper, associated_token::mint = mint, associated_token::authority = owner,
        associated_token::token_program = rune_program)]
    pub owner_runes: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"treasury"], bump = config.treasury_bump)]
    pub treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"pool"], bump = config.pool_bump)]
    pub pool_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [b"buffer"], bump = config.buffer_bump)]
    pub buffer_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub rune_program: Interface<'info, TokenInterface>,
    pub usdc_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}
