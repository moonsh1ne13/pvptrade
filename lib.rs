use anchor_lang::prelude::*;
use anchor_lang::solana_program::system_instruction;
use anchor_lang::solana_program::sysvar::clock::Clock;
use pyth_sdk_solana::state::SolanaPriceAccount;

declare_id!("REPLACE_WITH_PROGRAM_ID"); // Автоподстановка ниже

#[program]
pub mod pvp_oracle {
    use super::*;

    pub fn create_lobby(
        ctx: Context<CreateLobby>,
        stake_lamports: u64,
        deposit_lamports: u64,
        duration_sec: u64,
        fee_bps: u16,
        lobby_seed: u64,
    ) -> Result<()> {
        require!(fee_bps <= 10_000, PvPErr::BadFee);

        let total = stake_lamports
            .checked_add(deposit_lamports)
            .ok_or(PvPErr::Overflow)?;
        transfer_sol(
            ctx.accounts.creator.to_account_info(),
            ctx.accounts.sol_vault.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
            total,
        )?;

        let lobby = &mut ctx.accounts.lobby;
        lobby.tag = TAG_LOBBY;
        lobby.bump = *ctx.bumps.get("sol_vault").unwrap();
        lobby.status = Status::Waiting as u8;
        lobby.fee_bps = fee_bps;

        lobby.creator = ctx.accounts.creator.key();
        lobby.player2 = Pubkey::default();
        lobby.fee_wallet = ctx.accounts.fee_wallet.key();
        lobby.price_feed = ctx.accounts.price_feed.key();

        lobby.lobby_seed = lobby_seed;
        lobby.stake_lamports = stake_lamports;
        lobby.deposit_lamports = deposit_lamports;
        lobby.duration_sec = duration_sec;
        lobby.start_ts = 0;
        lobby.end_ts = 0;

        lobby.p1_main = ctx.accounts.creator.key();
        lobby.p2_main = Pubkey::default();
        lobby.p1_match = ctx.accounts.p1_match.key();
        lobby.p2_match = Pubkey::default();

        lobby.p1_cash = 0;
        lobby.p1_pos = 0;
        lobby.p2_cash = 0;
        lobby.p2_pos = 0;

        Ok(())
    }

    pub fn join_lobby(ctx: Context<JoinLobby>) -> Result<()> {
        let lobby = &mut ctx.accounts.lobby;
        require!(lobby.tag == TAG_LOBBY, PvPErr::BadState);
        require!(lobby.status == Status::Waiting as u8, PvPErr::BadState);
        require!(lobby.fee_wallet == ctx.accounts.fee_wallet.key(), PvPErr::BadAccounts);
        require!(lobby.price_feed == ctx.accounts.price_feed.key(), PvPErr::BadAccounts);

        let total = lobby
            .stake_lamports
            .checked_add(lobby.deposit_lamports)
            .ok_or(PvPErr::Overflow)?;
        transfer_sol(
            ctx.accounts.p2.to_account_info(),
            ctx.accounts.sol_vault.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
            total,
        )?;

        let now = Clock::get()?.unix_timestamp;
        let feed = SolanaPriceAccount::account_info_to_feed(&ctx.accounts.price_feed.to_account_info())?;
        let px = feed.get_price_no_older_than(now, 120).ok_or(PvPErr::StalePrice)?;
        let price_micro_usd = scale_price_to_micro(px.price, px.expo)?;

        let p_cash = mul_div_u128_to_i128(
            lobby.deposit_lamports as u128,
            price_micro_usd as u128,
            1_000_000_000u128,
        )?;

        lobby.player2 = ctx.accounts.p2.key();
        lobby.p2_main = ctx.accounts.p2.key();
        lobby.p2_match = ctx.accounts.p2_match.key();

        lobby.p1_cash = p_cash;
        lobby.p2_cash = p_cash;
        lobby.p1_pos = 0;
        lobby.p2_pos = 0;

        lobby.start_ts = now;
        lobby.end_ts = now + lobby.duration_sec as i64;
        lobby.status = Status::Active as u8;
        Ok(())
    }

    pub fn place_order(ctx: Context<PlaceOrder>, qty: i64) -> Result<()> {
        let lobby = &mut ctx.accounts.lobby;
        require!(lobby.status == Status::Active as u8, PvPErr::BadState);
        let now = Clock::get()?.unix_timestamp;
        require!(now <= lobby.end_ts, PvPErr::MatchEnded);

        let is_p1 = ctx.accounts.signer.key() == lobby.p1_match;
        let is_p2 = ctx.accounts.signer.key() == lobby.p2_match;
        require!(is_p1 || is_p2, PvPErr::NotMatchSigner);

        let feed = SolanaPriceAccount::account_info_to_feed(&ctx.accounts.price_feed.to_account_info())?;
        let px = feed.get_price_no_older_than(now, 120).ok_or(PvPErr::StalePrice)?;
        let price_micro_usd = scale_price_to_micro(px.price, px.expo)?;

        let qty_i = qty as i128;
        let cost = qty_i
            .checked_mul(price_micro_usd).ok_or(PvPErr::Overflow)?
            .checked_div(1_000_000).ok_or(PvPErr::Overflow)?;

        if is_p1 {
            let new_cash = lobby.p1_cash.checked_sub(cost).ok_or(PvPErr::Overflow)?;
            require!(new_cash >= 0, PvPErr::NoCollateral);
            lobby.p1_cash = new_cash;
            lobby.p1_pos = lobby.p1_pos.checked_add(qty_i).ok_or(PvPErr::Overflow)?;
        } else {
            let new_cash = lobby.p2_cash.checked_sub(cost).ok_or(PvPErr::Overflow)?;
            require!(new_cash >= 0, PvPErr::NoCollateral);
            lobby.p2_cash = new_cash;
            lobby.p2_pos = lobby.p2_pos.checked_add(qty_i).ok_or(PvPErr::Overflow)?;
        }
        Ok(())
    }

    pub fn settle(ctx: Context<Settle>) -> Result<()> {
        let lobby = &mut ctx.accounts.lobby;
        require!(lobby.status == Status::Active as u8, PvPErr::BadState);
        let now = Clock::get()?.unix_timestamp;
        require!(now >= lobby.end_ts, PvPErr::MatchNotFinished);
        require!(lobby.fee_wallet == ctx.accounts.fee_wallet.key(), PvPErr::BadAccounts);
        require!(lobby.price_feed == ctx.accounts.price_feed.key(), PvPErr::BadAccounts);

        let feed = SolanaPriceAccount::account_info_to_feed(&ctx.accounts.price_feed.to_account_info())?;
        let px = feed.get_price_no_older_than(now, 300).ok_or(PvPErr::StalePrice)?;
        let price_micro_usd = scale_price_to_micro(px.price, px.expo)?;

        let p1_equity = lobby.p1_cash
            .checked_add(
                lobby.p1_pos.checked_mul(price_micro_usd).ok_or(PvPErr::Overflow)?
                    .checked_div(1_000_000).ok_or(PvPErr::Overflow)?
            ).ok_or(PvPErr::Overflow)?;
        let p2_equity = lobby.p2_cash
            .checked_add(
                lobby.p2_pos.checked_mul(price_micro_usd).ok_or(PvPErr::Overflow)?
                    .checked_div(1_000_000).ok_or(PvPErr::Overflow)?
            ).ok_or(PvPErr::Overflow)?;

        let pot = lobby.stake_lamports
            .checked_add(lobby.deposit_lamports).ok_or(PvPErr::Overflow)?
            .checked_mul(2).ok_or(PvPErr::Overflow)?;
        let fee = (pot as u128)
            .checked_mul(lobby.fee_bps as u128).ok_or(PvPErr::Overflow)?
            .checked_div(10_000).ok_or(PvPErr::Overflow)? as u64;
        let remain = pot.checked_sub(fee).ok_or(PvPErr::Overflow)?;

        transfer_signed_from_vault(
            ctx.accounts.sol_vault.to_account_info(),
            ctx.accounts.fee_wallet.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
            ctx.accounts.lobby.key(),
            ctx.accounts.lobby.bump,
            fee,
        )?;

        let (to_p1, to_p2) = if p1_equity > p2_equity {
            (remain, 0)
        } else if p2_equity > p1_equity {
            (0, remain)
        } else {
            (remain/2, remain - remain/2)
        };

        if to_p1 > 0 {
            transfer_signed_from_vault(
                ctx.accounts.sol_vault.to_account_info(),
                ctx.accounts.p1_main.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
                ctx.accounts.lobby.key(),
                ctx.accounts.lobby.bump,
                to_p1,
            )?;
        }
        if to_p2 > 0 {
            transfer_signed_from_vault(
                ctx.accounts.sol_vault.to_account_info(),
                ctx.accounts.p2_main.to_account_info(),
                ctx.accounts.system_program.to_account_info(),
                ctx.accounts.lobby.key(),
                ctx.accounts.lobby.bump,
                to_p2,
            )?;
        }

        lobby.status = Status::Ended as u8;
        Ok(())
    }

    pub fn cancel_if_no_opponent(ctx: Context<Cancel>) -> Result<()> {
        let lobby = &mut ctx.accounts.lobby;
        require!(lobby.status == Status::Waiting as u8, PvPErr::BadState);
        require!(lobby.creator == ctx.accounts.creator.key(), PvPErr::BadAccounts);

        let refund = lobby.stake_lamports
            .checked_add(lobby.deposit_lamports).ok_or(PvPErr::Overflow)?;
        transfer_signed_from_vault(
            ctx.accounts.sol_vault.to_account_info(),
            ctx.accounts.creator.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
            ctx.accounts.lobby.key(),
            ctx.accounts.lobby.bump,
            refund,
        )?;

        lobby.status = Status::Canceled as u8;
        Ok(())
    }
}

// ---------- STATE / ACCOUNTS ----------

const TAG_LOBBY: u8 = 1;

#[account]
pub struct Lobby {
    pub tag: u8,
    pub bump: u8,
    pub status: u8,
    pub fee_bps: u16,

    pub creator: Pubkey,
    pub player2: Pubkey,
    pub fee_wallet: Pubkey,
    pub price_feed: Pubkey,

    pub lobby_seed: u64,
    pub stake_lamports: u64,
    pub deposit_lamports: u64,
    pub duration_sec: u64,
    pub start_ts: i64,
    pub end_ts: i64,

    pub p1_main: Pubkey,
    pub p2_main: Pubkey,
    pub p1_match: Pubkey,
    pub p2_match: Pubkey,

    pub p1_cash: i128,
    pub p1_pos: i128,
    pub p2_cash: i128,
    pub p2_pos: i128,
}

#[derive(Accounts)]
#[instruction(stake_lamports: u64, deposit_lamports: u64, duration_sec: u64, fee_bps: u16, lobby_seed: u64)]
pub struct CreateLobby<'info> {
    #[account(mut)]
    pub creator: Signer<'info>,
    /// CHECK:
    #[account(mut)]
    pub fee_wallet: UncheckedAccount<'info>,
    /// CHECK:
    pub price_feed: UncheckedAccount<'info>,

    #[account(
        init,
        payer = creator,
        space = 8 + 381,
        seeds = [b"lobby", creator.key().as_ref(), &lob_]()
